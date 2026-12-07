//! Telegram adapter: Bot API long polling (`getUpdates`) with a durable low-water cursor,
//! HTML rendering, inline-keyboard approvals with a per-prompt nonce.
//!
//! The cursor persisted is a low-water mark: the oldest update still being handled, else the next
//! one to request. A restart therefore replays at most the updates that were mid-turn, and never
//! skips one. (`getUpdates(offset=N)` is Telegram's own acknowledgement, so a crash mid-turn can
//! still lose that single in-flight message; this bounds duplicate replay, not loss.)
use super::driver::Driver;
use super::*;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Bot API hard limit for a message body, in UTF-16 code units.
pub const API_LIMIT_UTF16: usize = 4096;
/// Chunk size handed to the driver: headroom for HTML escaping.
pub const MAX_CHARS: usize = 3500;
const MAX_CALLBACK_BYTES: usize = 64;

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Markdown -> Telegram's HTML subset (`b`, `code`, `pre`, `a`). Everything else is escaped text.
pub fn to_html(md: &str) -> String {
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    let mut out: Vec<String> = Vec::new();
    let mut code: Option<Vec<String>> = None;
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            match code.take() {
                Some(body) => out.push(format!("<pre>{}</pre>", html_escape(&body.join("\n")))),
                None => code = Some(vec![]),
            }
            continue;
        }
        if let Some(b) = code.as_mut() {
            b.push(line.to_string());
            continue;
        }
        let parts: Vec<&str> = line.split('`').collect();
        let balanced = parts.len() % 2 == 1;
        let conv: Vec<String> = parts
            .iter()
            .enumerate()
            .map(|(i, seg)| {
                if balanced && i % 2 == 1 {
                    return format!("<code>{}</code>", html_escape(seg));
                }
                let e = html_escape(seg);
                let e = re(&HEAD, r"^#{1,6}\s+(.*)$")
                    .replace(&e, "<b>$1</b>")
                    .into_owned();
                let e = re(&BOLD, r"\*\*(.+?)\*\*")
                    .replace_all(&e, "<b>$1</b>")
                    .into_owned();
                re(&LINK, r"\[([^\]]+)\]\((https?://[^)\s]+)\)")
                    .replace_all(&e, |c: &regex::Captures| {
                        format!("<a href=\"{}\">{}</a>", c[2].replace('"', "%22"), &c[1])
                    })
                    .into_owned()
            })
            .collect();
        // An unbalanced backtick stays literal.
        out.push(if balanced {
            conv.concat()
        } else {
            conv.join("`")
        });
    }
    // An unterminated fence is rendered as code rather than dropped.
    if let Some(body) = code {
        out.push(format!("<pre>{}</pre>", html_escape(&body.join("\n"))));
    }
    out.join("\n")
}

// ---------------------------------------------------------------------------------------------
// client + transport
// ---------------------------------------------------------------------------------------------

pub struct TelegramClient {
    http: reqwest::Client,
    base: String,
}

impl TelegramClient {
    pub fn new(token: &str, api_base: &str, timeout: Duration) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .unwrap_or_default(),
            base: format!("{}/bot{token}", api_base.trim_end_matches('/')),
        }
    }

    /// One Bot API call; waits out a single 429 `retry_after`. Errors never contain the token.
    pub async fn api(&self, method: &str, body: &Value) -> Result<Value> {
        for attempt in 0..2 {
            let resp = self
                .http
                .post(format!("{}/{method}", self.base))
                .json(body)
                .send()
                .await
                .map_err(|e| anyhow!("telegram {method}: {}", e.without_url()))?;
            let status = resp.status();
            let v: Value = resp
                .json()
                .await
                .map_err(|e| anyhow!("telegram {method}: HTTP {status}: {}", e.without_url()))?;
            if v.get("ok").and_then(|o| o.as_bool()) == Some(true) {
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            let retry = v
                .pointer("/parameters/retry_after")
                .and_then(|r| r.as_u64());
            if let (Some(s), 0) = (retry, attempt) {
                tokio::time::sleep(Duration::from_secs(s.min(30))).await;
                continue;
            }
            let d = v
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("error");
            return Err(anyhow!("telegram {method}: {d}"));
        }
        Err(anyhow!("telegram {method}: rate limited"))
    }
}

pub struct TelegramTransport {
    client: Arc<TelegramClient>,
}

impl TelegramTransport {
    pub fn new(client: Arc<TelegramClient>) -> Self {
        Self { client }
    }

    fn target(to: &ChatRef) -> Value {
        let chat_id: Value = to
            .channel
            .parse::<i64>()
            .map(|n| json!(n))
            .unwrap_or_else(|_| json!(to.channel));
        let mut b = json!({ "chat_id": chat_id });
        if let Some(t) = to.thread.as_ref().and_then(|t| t.parse::<i64>().ok()) {
            b["message_thread_id"] = json!(t);
        }
        b
    }

    fn msg_id(v: &Value) -> Option<String> {
        v.get("message_id")
            .and_then(|m| m.as_i64())
            .map(|m| m.to_string())
    }
}

/// `a:<request id>:<nonce>:<1|0|t>`; None when it would exceed Telegram's 64-byte limit.
pub fn callback_data(request_id: &str, nonce: &str, d: char) -> Option<String> {
    let s = format!("a:{request_id}:{nonce}:{d}");
    (s.len() <= MAX_CALLBACK_BYTES).then_some(s)
}

/// Parse `callback_data` right-to-left so a request id containing `:` still resolves.
pub fn parse_callback_data(data: &str) -> Option<(String, String, Decision)> {
    let rest = data.strip_prefix("a:")?;
    let (rest, d) = rest.rsplit_once(':')?;
    let (id, nonce) = rest.rsplit_once(':')?;
    let decision = match d {
        "1" => Decision::Approve,
        "0" => Decision::Deny,
        "t" => Decision::Trust,
        _ => return None,
    };
    (!id.is_empty() && !nonce.is_empty()).then(|| (id.to_string(), nonce.to_string(), decision))
}

#[async_trait]
impl Transport for TelegramTransport {
    fn name(&self) -> &str {
        "telegram"
    }
    fn max_chars(&self) -> usize {
        MAX_CHARS
    }
    async fn send(&self, to: &ChatRef, text: &str) -> Result<Option<String>> {
        let html = to_html(text);
        let mut body = Self::target(to);
        if utf16_len(&html) <= API_LIMIT_UTF16 {
            body["text"] = json!(html);
            body["parse_mode"] = json!("HTML");
            match self.client.api("sendMessage", &body).await {
                Ok(v) => return Ok(Self::msg_id(&v)),
                // Malformed entities: fall through and send the raw text instead.
                Err(e) if e.to_string().contains("can't parse entities") => {}
                Err(e) => return Err(e),
            }
        }
        let plain: String = text.chars().take(API_LIMIT_UTF16 / 2).collect();
        body["text"] = json!(plain);
        body.as_object_mut().unwrap().remove("parse_mode");
        let v = self.client.api("sendMessage", &body).await?;
        Ok(Self::msg_id(&v))
    }
    async fn edit(&self, to: &ChatRef, msg_id: &str, text: &str) -> Result<()> {
        let mut body = Self::target(to);
        body.as_object_mut().unwrap().remove("message_thread_id");
        body["message_id"] = json!(msg_id
            .parse::<i64>()
            .map_err(|_| anyhow!("bad message id"))?);
        body["text"] = json!(to_html(text));
        body["parse_mode"] = json!("HTML");
        self.client.api("editMessageText", &body).await?;
        Ok(())
    }
    async fn send_approval(&self, to: &ChatRef, p: &ApprovalPrompt) -> Result<Option<String>> {
        let (Some(ok), Some(no), Some(tr)) = (
            callback_data(&p.request_id, &p.nonce, '1'),
            callback_data(&p.request_id, &p.nonce, '0'),
            callback_data(&p.request_id, &p.nonce, 't'),
        ) else {
            return Err(anyhow!(
                "approval request id too long for a Telegram button"
            ));
        };
        let mut body = Self::target(to);
        body["text"] = json!(format!(
            "<b>Approval needed</b> <code>#{}</code>\n<code>{}</code> {}\n{}",
            html_escape(&p.request_id),
            html_escape(&p.tool),
            html_escape(&p.summary),
            html_escape(&p.reason)
        ));
        body["parse_mode"] = json!("HTML");
        body["reply_markup"] = json!({"inline_keyboard": [[
            {"text": "Approve", "callback_data": ok},
            {"text": "Deny", "callback_data": no},
            {"text": "Trust chat", "callback_data": tr}
        ]]});
        let v = self.client.api("sendMessage", &body).await?;
        Ok(Self::msg_id(&v))
    }
    async fn send_choices(
        &self,
        to: &ChatRef,
        text: &str,
        choices: &[Choice],
    ) -> Result<Option<String>> {
        let rows: Vec<Value> = choices
            .iter()
            .filter_map(|c| {
                let data = choice_data(&c.command)?;
                let label: String = c.label.chars().take(60).collect();
                Some(json!([{"text": label, "callback_data": data}]))
            })
            .collect();
        if rows.is_empty() {
            return self.send(to, text).await;
        }
        let mut body = Self::target(to);
        body["text"] = json!(html_escape(text));
        body["parse_mode"] = json!("HTML");
        body["reply_markup"] = json!({"inline_keyboard": rows});
        let v = self.client.api("sendMessage", &body).await?;
        Ok(Self::msg_id(&v))
    }
}

/// `c:<chat command>`: a picker button. None when it would exceed Telegram's 64-byte limit.
pub fn choice_data(command: &str) -> Option<String> {
    let s = format!("c:{command}");
    (s.len() <= MAX_CALLBACK_BYTES).then_some(s)
}

/// The `setMyCommands` body: the bot menu, generated from the shared command table.
pub fn menu_commands_body() -> Value {
    let cmds: Vec<Value> = super::driver::telegram_menu()
        .into_iter()
        .map(|(c, d)| json!({"command": c, "description": d}))
        .collect();
    json!({"commands": cmds})
}

// ---------------------------------------------------------------------------------------------
// update parsing
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub struct Parsed {
    pub inbound: Option<Inbound>,
    /// `callback_query.id` to acknowledge, and the (chat, message) whose keyboard to clear.
    pub callback: Option<(String, i64, i64)>,
}

pub fn parse_update(u: &Value, bot_username: &str, bot_id: i64) -> Parsed {
    let none = Parsed {
        inbound: None,
        callback: None,
    };
    if let Some(cb) = u.get("callback_query") {
        let (Some(id), Some(data), Some(from), Some(chat), Some(mid)) = (
            cb.get("id").and_then(|v| v.as_str()),
            cb.get("data").and_then(|v| v.as_str()),
            cb.pointer("/from/id").and_then(|v| v.as_i64()),
            cb.pointer("/message/chat/id").and_then(|v| v.as_i64()),
            cb.pointer("/message/message_id").and_then(|v| v.as_i64()),
        ) else {
            return none;
        };
        // A picker button: runs its command as if the presser had typed it.
        if let Some(cmd) = data.strip_prefix("c:").filter(|c| c.starts_with('/')) {
            let thread = cb
                .pointer("/message/message_thread_id")
                .and_then(|t| t.as_i64())
                .map(|t| t.to_string());
            let direct =
                cb.pointer("/message/chat/type").and_then(|t| t.as_str()) == Some("private");
            return Parsed {
                inbound: Some(Inbound::Message(InboundMessage {
                    chat: ChatRef::new("telegram", &chat.to_string(), thread.as_deref()),
                    sender: from.to_string(),
                    sender_name: cb
                        .pointer("/from/first_name")
                        .and_then(|n| n.as_str())
                        .map(String::from),
                    text: cmd.to_string(),
                    msg_id: format!("cb-{id}"),
                    msg_ts: None,
                    is_direct: direct,
                    mentioned: true,
                    trusted: false,
                })),
                callback: Some((id.to_string(), chat, mid)),
            };
        }
        let Some((rid, nonce, decision)) = parse_callback_data(data) else {
            return none;
        };
        let thread = cb
            .pointer("/message/message_thread_id")
            .and_then(|t| t.as_i64())
            .map(|t| t.to_string());
        return Parsed {
            inbound: Some(Inbound::Action(ApprovalAction {
                chat: ChatRef::new("telegram", &chat.to_string(), thread.as_deref()),
                sender: from.to_string(),
                request_id: rid,
                nonce,
                decision,
            })),
            callback: Some((id.to_string(), chat, mid)),
        };
    }
    let Some(m) = u.get("message") else {
        return none;
    };
    if m.pointer("/from/is_bot").and_then(|b| b.as_bool()) == Some(true) {
        return none;
    }
    let (Some(chat), Some(from), Some(mid)) = (
        m.pointer("/chat/id").and_then(|v| v.as_i64()),
        m.pointer("/from/id").and_then(|v| v.as_i64()),
        m.get("message_id").and_then(|v| v.as_i64()),
    ) else {
        return none;
    };
    let raw = m
        .get("text")
        .or_else(|| m.get("caption"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    if raw.trim().is_empty() {
        return none;
    }
    let direct = m.pointer("/chat/type").and_then(|t| t.as_str()) == Some("private");
    let handle = format!("@{}", bot_username.to_ascii_lowercase());
    let by_handle = !bot_username.is_empty() && raw.to_ascii_lowercase().contains(&handle);
    let reply_to_bot = m
        .pointer("/reply_to_message/from/id")
        .and_then(|v| v.as_i64())
        .is_some_and(|id| bot_id != 0 && id == bot_id);
    // `/cmd@bot` addresses the bot too.
    let thread = (m.get("is_topic_message").and_then(|t| t.as_bool()) == Some(true))
        .then(|| m.get("message_thread_id").and_then(|t| t.as_i64()))
        .flatten()
        .map(|t| t.to_string());
    let text = if by_handle && !raw.trim_start().starts_with('/') {
        // Strip the mention (case-insensitively) but keep the rest of the sentence.
        let re = Regex::new(&format!("(?i){}", regex::escape(&handle))).unwrap();
        re.replace_all(raw, "").trim().to_string()
    } else {
        raw.trim().to_string()
    };
    let name = m
        .pointer("/from/first_name")
        .and_then(|n| n.as_str())
        .map(String::from);
    Parsed {
        inbound: Some(Inbound::Message(InboundMessage {
            chat: ChatRef::new("telegram", &chat.to_string(), thread.as_deref()),
            sender: from.to_string(),
            sender_name: name,
            text,
            msg_id: mid.to_string(),
            msg_ts: Some(mid.to_string()),
            is_direct: direct,
            mentioned: by_handle || reply_to_bot,
            trusted: false,
        })),
        callback: None,
    }
}

// ---------------------------------------------------------------------------------------------
// long polling with a durable cursor
// ---------------------------------------------------------------------------------------------

pub struct Poller {
    client: Arc<TelegramClient>,
    driver: Arc<Driver>,
    bot_username: String,
    bot_id: i64,
    offset_path: Option<PathBuf>,
    poll_timeout: u64,
    in_flight: Mutex<BTreeSet<i64>>,
    /// Next offset to request: highest update id seen + 1.
    observed: AtomicI64,
    persisted: Mutex<i64>,
}

pub fn load_offset(p: &std::path::Path) -> i64 {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("offset").and_then(|o| o.as_i64()))
        .filter(|o| *o >= 0)
        .unwrap_or(0)
}

impl Poller {
    pub fn new(
        client: Arc<TelegramClient>,
        driver: Arc<Driver>,
        bot_username: &str,
        bot_id: i64,
        offset_path: Option<PathBuf>,
        poll_timeout: u64,
    ) -> Arc<Self> {
        let start = offset_path.as_deref().map(load_offset).unwrap_or(0);
        Arc::new(Self {
            client,
            driver,
            bot_username: bot_username.to_string(),
            bot_id,
            offset_path,
            poll_timeout,
            in_flight: Mutex::new(BTreeSet::new()),
            observed: AtomicI64::new(start),
            persisted: Mutex::new(start),
        })
    }

    pub fn persistable_offset(&self) -> i64 {
        let observed = self.observed.load(Ordering::SeqCst);
        match self.in_flight.lock().unwrap().iter().next() {
            Some(oldest) => (*oldest).min(observed),
            None => observed,
        }
    }

    /// Write the low-water mark; never regresses (two finishing turns race to write).
    fn persist(&self) {
        let Some(p) = &self.offset_path else { return };
        let want = self.persistable_offset();
        let mut cur = self.persisted.lock().unwrap();
        if want <= *cur {
            return;
        }
        if crate::store::atomic_write(p, json!({"offset": want}).to_string().as_bytes()).is_ok() {
            *cur = want;
        }
    }

    async fn dispatch(self: Arc<Self>, update_id: i64, u: Value) {
        let parsed = parse_update(&u, &self.bot_username, self.bot_id);
        if let Some((cb_id, chat, mid)) = &parsed.callback {
            let _ = self
                .client
                .api("answerCallbackQuery", &json!({"callback_query_id": cb_id}))
                .await;
            // Take the buttons off so a second press cannot be mistaken for a fresh prompt.
            let _ = self
                .client
                .api(
                    "editMessageReplyMarkup",
                    &json!({"chat_id": chat, "message_id": mid, "reply_markup": {"inline_keyboard": []}}),
                )
                .await;
        }
        if let Some(inb) = parsed.inbound {
            self.driver.handle(inb).await;
        }
        self.in_flight.lock().unwrap().remove(&update_id);
        self.persist();
    }

    /// One `getUpdates` round; returns how many updates were handed to handlers.
    pub async fn poll_once(self: &Arc<Self>) -> Result<usize> {
        let offset = self.observed.load(Ordering::SeqCst);
        let v = self
            .client
            .api(
                "getUpdates",
                &json!({"offset": offset, "timeout": self.poll_timeout,
                        "allowed_updates": ["message", "callback_query"]}),
            )
            .await?;
        let updates = v.as_array().cloned().unwrap_or_default();
        let mut n = 0;
        // Register the whole batch before any handler can finish and advance the cursor.
        let mut work = Vec::new();
        for u in updates {
            let Some(id) = u.get("update_id").and_then(|i| i.as_i64()) else {
                continue;
            };
            self.in_flight.lock().unwrap().insert(id);
            self.observed.fetch_max(id + 1, Ordering::SeqCst);
            work.push((id, u));
        }
        for (id, u) in work {
            n += 1;
            tokio::spawn(self.clone().dispatch(id, u));
        }
        self.persist();
        Ok(n)
    }

    /// Publish the bot's command menu (`setMyCommands`); a failure is logged, never fatal.
    pub async fn register_commands(&self) -> bool {
        match self
            .client
            .api("setMyCommands", &menu_commands_body())
            .await
        {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!("telegram setMyCommands failed: {e:#}");
                false
            }
        }
    }

    pub async fn run(self: Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) {
        self.register_commands().await;
        let mut backoff = 1u64;
        loop {
            if *stop.borrow() {
                return;
            }
            let res = tokio::select! {
                _ = stop.changed() => continue,
                r = self.poll_once() => r,
            };
            match res {
                Ok(_) => backoff = 1,
                Err(e) => {
                    tracing::warn!("telegram poll failed: {e:#}");
                    tokio::select! {
                        _ = stop.changed() => {},
                        _ = tokio::time::sleep(Duration::from_secs(backoff)) => {},
                    }
                    backoff = (backoff * 2).min(30);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::driver::tests::*;
    use super::super::http::tests::start;
    use super::super::http::{Handler, Request, Response, Router};
    use super::*;

    #[test]
    fn html_rendering() {
        let md = "# Head\nuse **bold** and `a<b` & [x](https://e.com/?a=1&b=2)\n```rust\nlet x = 1 < 2;\n```\ntail `unbalanced";
        let h = to_html(md);
        assert!(h.contains("<b>Head</b>"));
        assert!(
            h.contains("<b>bold</b>")
                && h.contains("<code>a&lt;b</code>")
                && h.contains("&amp; <a href")
        );
        assert!(h.contains("https://e.com/?a=1&amp;b=2"));
        assert!(h.contains("<pre>let x = 1 &lt; 2;</pre>"));
        assert!(h.contains("tail `unbalanced"));
        assert_eq!(utf16_len("a\u{1F600}"), 3);
    }

    #[test]
    fn callback_data_roundtrip_and_budget() {
        let d = callback_data("12", "abcdef012345", 't').unwrap();
        assert_eq!(
            parse_callback_data(&d),
            Some(("12".into(), "abcdef012345".into(), Decision::Trust))
        );
        assert!(callback_data(&"9".repeat(60), "abc", '1').is_none());
        assert_eq!(parse_callback_data("a:1:2:x"), None);
        assert_eq!(parse_callback_data("a:1:1"), None);
        assert_eq!(parse_callback_data("b:1:2:1"), None);
        // Legacy button without a nonce: the id slot is read as the nonce and the match fails closed later.
        assert!(parse_callback_data("a:5:1").is_none());
    }

    #[test]
    fn update_parsing() {
        let dm = json!({"update_id":1,"message":{"message_id":5,"from":{"id":7,"first_name":"Kev"},
            "chat":{"id":7,"type":"private"},"text":"hello"}});
        let Parsed {
            inbound: Some(Inbound::Message(m)),
            ..
        } = parse_update(&dm, "mybot", 100)
        else {
            panic!()
        };
        assert!(
            m.is_direct
                && !m.mentioned
                && m.sender == "7"
                && m.sender_name.as_deref() == Some("Kev")
        );

        let grp = json!({"update_id":2,"message":{"message_id":6,"from":{"id":7},"is_topic_message":true,"message_thread_id":42,
            "chat":{"id":-1001,"type":"supergroup"},"text":"@MyBot status please"}});
        let Parsed {
            inbound: Some(Inbound::Message(g)),
            ..
        } = parse_update(&grp, "mybot", 100)
        else {
            panic!()
        };
        assert!(!g.is_direct && g.mentioned);
        assert_eq!(g.text, "status please");
        assert_eq!(g.chat.channel, "-1001");
        assert_eq!(g.chat.thread.as_deref(), Some("42"));

        let reply = json!({"update_id":3,"message":{"message_id":7,"from":{"id":7},"chat":{"id":-1,"type":"group"},
            "text":"yes","reply_to_message":{"from":{"id":100}}}});
        let Parsed {
            inbound: Some(Inbound::Message(r)),
            ..
        } = parse_update(&reply, "mybot", 100)
        else {
            panic!()
        };
        assert!(r.mentioned);

        let bot = json!({"update_id":4,"message":{"message_id":8,"from":{"id":9,"is_bot":true},"chat":{"id":1,"type":"private"},"text":"x"}});
        assert!(parse_update(&bot, "mybot", 100).inbound.is_none());
        let sticker = json!({"update_id":5,"message":{"message_id":9,"from":{"id":9},"chat":{"id":1,"type":"private"}}});
        assert!(parse_update(&sticker, "mybot", 100).inbound.is_none());

        let cb = json!({"update_id":6,"callback_query":{"id":"cbq","from":{"id":7},"data":"a:3:nn:1",
            "message":{"message_id":55,"chat":{"id":7}}}});
        let p = parse_update(&cb, "mybot", 100);
        assert_eq!(p.callback, Some(("cbq".into(), 7, 55)));
        let Some(Inbound::Action(a)) = p.inbound else {
            panic!()
        };
        assert_eq!(
            (
                a.request_id.as_str(),
                a.nonce.as_str(),
                a.decision,
                a.sender.as_str()
            ),
            ("3", "nn", Decision::Approve, "7")
        );
    }

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Mock Bot API: serves queued updates once, records everything else.
    struct MockTg {
        calls: Calls,
        updates: Mutex<Vec<Value>>,
        fail_html_once: Mutex<bool>,
    }
    #[async_trait]
    impl Handler for MockTg {
        async fn handle(&self, r: Request) -> Response {
            let method = r.path.rsplit('/').next().unwrap_or("").to_string();
            let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            self.calls
                .lock()
                .unwrap()
                .push((method.clone(), body.clone()));
            match method.as_str() {
                "getUpdates" => {
                    let u: Vec<Value> = std::mem::take(&mut *self.updates.lock().unwrap());
                    if u.is_empty() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Response::json(200, &json!({"ok":true,"result":u}))
                }
                "sendMessage" => {
                    if body.get("parse_mode").is_some()
                        && std::mem::take(&mut *self.fail_html_once.lock().unwrap())
                    {
                        return Response::json(
                            400,
                            &json!({"ok":false,"description":"Bad Request: can't parse entities"}),
                        );
                    }
                    if body["chat_id"] == json!(666) {
                        return Response::json(
                            429,
                            &json!({"ok":false,"description":"Too Many Requests","parameters":{"retry_after":0}}),
                        );
                    }
                    Response::json(200, &json!({"ok":true,"result":{"message_id":321}}))
                }
                _ => Response::json(200, &json!({"ok":true,"result":true})),
            }
        }
    }

    async fn mock(
        updates: Vec<Value>,
    ) -> (String, Calls, Arc<MockTg>, tokio::sync::watch::Sender<bool>) {
        let calls: Calls = Default::default();
        let m = Arc::new(MockTg {
            calls: calls.clone(),
            updates: Mutex::new(updates),
            fail_html_once: Mutex::new(false),
        });
        let h: Arc<dyn Handler> = m.clone();
        let mut router = Router::new();
        for meth in [
            "getUpdates",
            "sendMessage",
            "editMessageText",
            "answerCallbackQuery",
            "editMessageReplyMarkup",
            "setMyCommands",
        ] {
            router = router.route("POST", &format!("/botTOK/{meth}"), h.clone());
        }
        let (addr, stop) = start(Arc::new(router)).await;
        (format!("http://{addr}"), calls, m, stop)
    }

    fn calls_of(c: &Calls, m: &str) -> Vec<Value> {
        c.lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == m)
            .map(|(_, v)| v.clone())
            .collect()
    }

    #[tokio::test]
    async fn transport_sends_html_threads_falls_back_and_retries() {
        let (base, calls, m, _stop) = mock(vec![]).await;
        let t = TelegramTransport::new(Arc::new(TelegramClient::new(
            "TOK",
            &base,
            Duration::from_secs(5),
        )));
        let id = t
            .send(&ChatRef::new("telegram", "7", Some("42")), "hi **x**")
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("321"));
        let s = calls_of(&calls, "sendMessage");
        assert_eq!(
            (
                s[0]["chat_id"].clone(),
                s[0]["message_thread_id"].clone(),
                s[0]["text"].clone()
            ),
            (json!(7), json!(42), json!("hi <b>x</b>"))
        );
        assert_eq!(s[0]["parse_mode"], "HTML");
        // HTML rejected once: resent as plain text.
        *m.fail_html_once.lock().unwrap() = true;
        t.send(&ChatRef::new("telegram", "7", None), "a <b> c")
            .await
            .unwrap();
        let s = calls_of(&calls, "sendMessage");
        assert_eq!(s.len(), 3);
        assert!(s[2].get("parse_mode").is_none());
        assert_eq!(s[2]["text"], "a <b> c");
        // 429 retry_after=0 then still 429 -> error without the token in it.
        let e = t
            .send(&ChatRef::new("telegram", "666", None), "x")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("Too Many Requests") && !e.contains("TOK"), "{e}");
        // Oversize HTML falls back to truncated plain text rather than failing.
        t.send(&ChatRef::new("telegram", "7", None), &"<".repeat(2500))
            .await
            .unwrap();
        let last = calls_of(&calls, "sendMessage").pop().unwrap();
        assert!(last.get("parse_mode").is_none());
    }

    #[tokio::test]
    async fn approval_keyboard_has_nonced_buttons() {
        let (base, calls, _m, _stop) = mock(vec![]).await;
        let t = TelegramTransport::new(Arc::new(TelegramClient::new(
            "TOK",
            &base,
            Duration::from_secs(5),
        )));
        let p = ApprovalPrompt {
            request_id: "3".into(),
            nonce: "abc123".into(),
            tool: "bash".into(),
            summary: "ls <dir>".into(),
            reason: "ask".into(),
        };
        t.send_approval(&ChatRef::new("telegram", "7", None), &p)
            .await
            .unwrap();
        let s = &calls_of(&calls, "sendMessage")[0];
        let row = &s["reply_markup"]["inline_keyboard"][0];
        assert_eq!(row[0]["callback_data"], "a:3:abc123:1");
        assert_eq!(row[1]["callback_data"], "a:3:abc123:0");
        assert_eq!(row[2]["callback_data"], "a:3:abc123:t");
        assert!(s["text"].as_str().unwrap().contains("ls &lt;dir&gt;"));
        let long = ApprovalPrompt {
            request_id: "9".repeat(60),
            ..p
        };
        assert!(t
            .send_approval(&ChatRef::new("telegram", "7", None), &long)
            .await
            .is_err());
    }

    #[test]
    fn cursor_is_low_water_and_monotonic() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("routing").join("telegram_offset.json");
        let (drv, _t) = setup(
            cfg_with("telegram", &["7"]),
            EchoRunner::new(false),
            "telegram",
        );
        let client = Arc::new(TelegramClient::new(
            "TOK",
            "http://127.0.0.1:1",
            Duration::from_secs(1),
        ));
        let p = Poller::new(client, drv, "mybot", 100, Some(path.clone()), 0);
        assert_eq!(load_offset(&path), 0);
        p.in_flight.lock().unwrap().extend([10, 11, 12]);
        p.observed.store(13, Ordering::SeqCst);
        assert_eq!(p.persistable_offset(), 10);
        p.persist();
        assert_eq!(load_offset(&path), 10);
        p.in_flight.lock().unwrap().remove(&10);
        p.persist();
        assert_eq!(load_offset(&path), 11);
        // Finishing out of order never regresses the file.
        p.in_flight.lock().unwrap().clear();
        p.persist();
        assert_eq!(load_offset(&path), 13);
        p.in_flight.lock().unwrap().insert(5);
        p.persist();
        assert_eq!(load_offset(&path), 13);
        // Garbage cursor reads as 0.
        std::fs::write(&path, "{\"offset\": -4}").unwrap();
        assert_eq!(load_offset(&path), 0);
        std::fs::write(&path, "nope").unwrap();
        assert_eq!(load_offset(&path), 0);
    }

    #[tokio::test]
    async fn poll_loop_runs_turn_answers_button_and_persists_cursor() {
        let updates = vec![
            json!({"update_id":50,"message":{"message_id":1,"from":{"id":7,"first_name":"K"},"chat":{"id":7,"type":"private"},"text":"ping"}}),
            // Not allowlisted: dropped, but the cursor still moves past it.
            json!({"update_id":51,"message":{"message_id":2,"from":{"id":99},"chat":{"id":99,"type":"private"},"text":"let me in"}}),
            // Stale approval button.
            json!({"update_id":52,"callback_query":{"id":"cbq","from":{"id":7},"data":"a:9:zz:1","message":{"message_id":77,"chat":{"id":7}}}}),
        ];
        let (base, calls, _m, _stop) = mock(updates).await;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("telegram_offset.json");
        let (drv, mt) = setup(
            cfg_with("telegram", &["7"]),
            EchoRunner::new(false),
            "telegram",
        );
        let client = Arc::new(TelegramClient::new("TOK", &base, Duration::from_secs(5)));
        let poller = Poller::new(client, drv, "mybot", 100, Some(path.clone()), 0);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let h = tokio::spawn(poller.clone().run(stop_rx));
        for _ in 0..300 {
            if mt.texts().len() >= 2 && load_offset(&path) == 53 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        let texts = mt.texts();
        assert!(texts.contains(&"echo: ping".to_string()), "{texts:?}");
        assert!(
            texts.iter().any(|t| t.contains("no longer open")),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("let me in")));
        assert_eq!(load_offset(&path), 53);
        assert_eq!(calls_of(&calls, "answerCallbackQuery").len(), 1);
        assert_eq!(
            calls_of(&calls, "editMessageReplyMarkup")[0]["message_id"],
            77
        );
        // The poller asked for the persisted offset on later rounds.
        let gu = calls_of(&calls, "getUpdates");
        assert_eq!(gu[0]["offset"], 0);
        assert!(gu.iter().any(|g| g["offset"] == 53));
    }

    #[test]
    fn menu_comes_from_the_shared_command_table() {
        let b = menu_commands_body();
        let cmds = b["commands"].as_array().unwrap();
        let names: Vec<&str> = cmds
            .iter()
            .map(|c| c["command"].as_str().unwrap())
            .collect();
        for want in [
            "new",
            "compact",
            "ping",
            "agent",
            "sessions",
            "cron",
            "task",
            "dashboard",
            "help",
        ] {
            assert!(names.contains(&want), "{want} missing from {names:?}");
        }
        assert!(!names.contains(&"channel"), "slack-only commands stay out");
        assert!(cmds.len() <= 100);
    }

    #[test]
    fn picker_buttons_become_commands_from_the_presser() {
        assert_eq!(
            choice_data("/agent coder").as_deref(),
            Some("c:/agent coder")
        );
        assert!(choice_data(&format!("/resume {}", "x".repeat(70))).is_none());
        let u = json!({"update_id": 9, "callback_query": {"id": "cb1", "from": {"id": 7, "first_name": "Kev"},
            "data": "c:/agent coder",
            "message": {"message_id": 5, "message_thread_id": 3, "chat": {"id": 7, "type": "private"}}}});
        let p = parse_update(&u, "bot", 1);
        assert_eq!(p.callback, Some(("cb1".into(), 7, 5)));
        let Some(Inbound::Message(m)) = p.inbound else {
            panic!("{:?}", p.inbound)
        };
        assert_eq!(m.text, "/agent coder");
        assert_eq!(m.sender, "7");
        assert!(m.is_direct && m.mentioned && !m.trusted);
        assert_eq!(m.chat, ChatRef::new("telegram", "7", Some("3")));
        assert_eq!(m.msg_id, "cb-cb1");
        // Only commands: a stray `c:` payload that is not one is ignored.
        let u = json!({"update_id": 9, "callback_query": {"id": "cb2", "from": {"id": 7}, "data": "c:hello",
            "message": {"message_id": 5, "chat": {"id": 7, "type": "private"}}}});
        assert!(parse_update(&u, "bot", 1).inbound.is_none());
    }

    #[tokio::test]
    async fn choices_render_as_an_inline_keyboard_and_menu_is_registered() {
        let (base, calls, _m, _stop) = mock(vec![]).await;
        let client = Arc::new(TelegramClient::new("TOK", &base, Duration::from_secs(5)));
        let t = TelegramTransport::new(client.clone());
        let choices = vec![
            Choice {
                label: "coder - writes code".into(),
                command: "/agent coder".into(),
            },
            Choice {
                label: "too long".into(),
                command: format!("/agent {}", "n".repeat(80)),
            },
            Choice {
                label: "tester".into(),
                command: "/agent tester".into(),
            },
        ];
        t.send_choices(&ChatRef::new("telegram", "7", None), "Pick <one>", &choices)
            .await
            .unwrap();
        let s = calls_of(&calls, "sendMessage");
        assert_eq!(s[0]["text"], "Pick &lt;one&gt;");
        let kb = s[0]["reply_markup"]["inline_keyboard"].as_array().unwrap();
        assert_eq!(kb.len(), 2, "the over-long command is skipped");
        assert_eq!(kb[0][0]["callback_data"], "c:/agent coder");
        assert_eq!(kb[1][0]["text"], "tester");
        // No usable button: plain text.
        t.send_choices(
            &ChatRef::new("telegram", "7", None),
            "none",
            &[Choice {
                label: "x".into(),
                command: "y".repeat(90),
            }],
        )
        .await
        .unwrap();
        assert!(calls_of(&calls, "sendMessage")[1]
            .get("reply_markup")
            .is_none());
        let driver_poller = {
            let r = EchoRunner::new(false);
            let (d, _) = setup(cfg_with("telegram", &["7"]), r, "telegram");
            Poller::new(client, d, "bot", 1, None, 0)
        };
        assert!(driver_poller.register_commands().await);
        let m = calls_of(&calls, "setMyCommands");
        assert_eq!(m.len(), 1);
        assert!(m[0]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["command"] == "compact"));
    }
}
