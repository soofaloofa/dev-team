//! Slack adapter over the Events API (HTTP) with Block Kit approval buttons.
//!
//! Inbound: `POST /slack/events` (event_callback, url_verification) and `POST /slack/interactive`
//! (button presses), both authenticated with Slack's `v0` request signature. Outbound:
//! `chat.postMessage` / `chat.update` with the bot token. Socket Mode would need a websocket
//! client and is not implemented; the Events API covers the same surface behind a public URL.
use super::driver::Driver;
use super::http::{parse_form, Handler, Request, Response, Router};
use super::*;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const SIGNATURE_WINDOW_SECS: i64 = 300;
pub const MAX_CHARS: usize = 3900;
pub const ACTION_APPROVE: &str = "dt_approve";
pub const ACTION_DENY: &str = "dt_deny";
pub const ACTION_TRUST: &str = "dt_trust";

type HmacSha256 = Hmac<sha2::Sha256>;

/// Verify `X-Slack-Signature` = `v0=hex(hmac_sha256(secret, "v0:{ts}:{body}"))` within 5 minutes.
pub fn verify_signature(
    secret: &str,
    ts: Option<&str>,
    sig: Option<&str>,
    body: &[u8],
    now: i64,
) -> Result<(), &'static str> {
    let (Some(ts), Some(sig)) = (ts, sig) else {
        return Err("missing signature headers");
    };
    if secret.is_empty() {
        return Err("signing secret not configured");
    }
    let t: i64 = ts.parse().map_err(|_| "bad timestamp")?;
    if (now - t).abs() > SIGNATURE_WINDOW_SECS {
        return Err("stale timestamp");
    }
    let mut m = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| "bad secret")?;
    m.update(format!("v0:{ts}:").as_bytes());
    m.update(body);
    let want = format!("v0={}", hex::encode(m.finalize().into_bytes()));
    if ct_eq(&want, sig) {
        Ok(())
    } else {
        Err("signature mismatch")
    }
}

pub fn sign(secret: &str, ts: &str, body: &[u8]) -> String {
    let mut m = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    m.update(format!("v0:{ts}:").as_bytes());
    m.update(body);
    format!("v0={}", hex::encode(m.finalize().into_bytes()))
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Markdown -> Slack mrkdwn: escape control characters, `**b**` -> `*b*`, links, headings.
/// Code (fenced and inline) is escaped but otherwise untouched.
pub fn to_mrkdwn(md: &str) -> String {
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    let mut out = Vec::new();
    let mut fenced = false;
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            out.push(line.trim_end().to_string());
            continue;
        }
        if fenced {
            out.push(escape(line));
            continue;
        }
        let parts: Vec<&str> = line.split('`').collect();
        let conv: Vec<String> = parts
            .iter()
            .enumerate()
            .map(|(i, seg)| {
                let e = escape(seg);
                if i % 2 == 1 && parts.len() % 2 == 1 {
                    return e; // inside an inline code span
                }
                let e = re(&HEAD, r"^(#{1,6})\s+(.*)$")
                    .replace(&e, "*$2*")
                    .into_owned();
                let e = re(&BOLD, r"\*\*(.+?)\*\*")
                    .replace_all(&e, "*$1*")
                    .into_owned();
                re(&LINK, r"\[([^\]]+)\]\((https?://[^)\s]+)\)")
                    .replace_all(&e, "<$2|$1>")
                    .into_owned()
            })
            .collect();
        out.push(conv.join("`"));
    }
    out.join("\n")
}

/// Undo Slack's entity escaping and flatten `<url|label>` links in inbound text.
pub fn from_slack_text(text: &str, bot_user: &str) -> String {
    static LINK: OnceLock<Regex> = OnceLock::new();
    let t = if bot_user.is_empty() {
        text.to_string()
    } else {
        text.replace(&format!("<@{bot_user}>"), "")
    };
    let t =
        re(&LINK, r"<(https?://[^|>]+)(?:\|([^>]+))?>").replace_all(&t, |c: &regex::Captures| {
            c.get(2).map_or_else(
                || c[1].to_string(),
                |l| format!("{} ({})", l.as_str(), &c[1]),
            )
        });
    t.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

/// Map an Events API envelope to an inbound message, or `None` for anything we ignore
/// (bot traffic, edits, joins, unrelated event types).
pub fn parse_event(envelope: &Value, bot_user: &str) -> Option<Inbound> {
    let ev = envelope.get("event")?;
    let kind = ev.get("type")?.as_str()?;
    if kind != "message" && kind != "app_mention" {
        return None;
    }
    if ev.get("bot_id").is_some() {
        return None;
    }
    if let Some(st) = ev.get("subtype").and_then(|s| s.as_str()) {
        if st != "file_share" && st != "thread_broadcast" {
            return None;
        }
    }
    let user = ev.get("user")?.as_str()?;
    if !bot_user.is_empty() && user == bot_user {
        return None;
    }
    let raw = ev.get("text").and_then(|t| t.as_str()).unwrap_or("");
    let channel = ev.get("channel")?.as_str()?;
    let ts = ev.get("ts")?.as_str()?;
    let direct =
        ev.get("channel_type").and_then(|c| c.as_str()) == Some("im") || channel.starts_with('D');
    let mentioned =
        kind == "app_mention" || (!bot_user.is_empty() && raw.contains(&format!("<@{bot_user}>")));
    let thread_ts = ev.get("thread_ts").and_then(|t| t.as_str());
    let thread = if direct {
        thread_ts
    } else {
        // Channels thread every reply under the message that started the exchange.
        Some(thread_ts.unwrap_or(ts))
    };
    Some(Inbound::Message(InboundMessage {
        chat: ChatRef::new("slack", channel, thread),
        sender: user.into(),
        sender_name: None,
        text: from_slack_text(raw, bot_user),
        msg_id: ts.into(),
        msg_ts: Some(ts.into()),
        is_direct: direct,
        mentioned,
        trusted: false,
    }))
}

/// Map a `block_actions` interaction payload to an approval action.
pub fn parse_interaction(p: &Value) -> Option<Inbound> {
    if p.get("type")?.as_str()? != "block_actions" {
        return None;
    }
    let act = p.get("actions")?.as_array()?.first()?;
    let decision = match act.get("action_id")?.as_str()? {
        ACTION_APPROVE => Decision::Approve,
        ACTION_DENY => Decision::Deny,
        ACTION_TRUST => Decision::Trust,
        _ => return None,
    };
    let (id, nonce) = act.get("value")?.as_str()?.split_once(':')?;
    let channel = p.get("channel")?.get("id")?.as_str()?;
    let user = p.get("user")?.get("id")?.as_str()?;
    Some(Inbound::Action(ApprovalAction {
        chat: ChatRef::new("slack", channel, None),
        sender: user.into(),
        request_id: id.into(),
        nonce: nonce.into(),
        decision,
    }))
}

// ---------------------------------------------------------------------------------------------
// outbound
// ---------------------------------------------------------------------------------------------

pub struct SlackTransport {
    http: reqwest::Client,
    token: String,
    api_base: String,
}

impl SlackTransport {
    pub fn new(token: &str, api_base: &str) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_default(),
            token: token.to_string(),
            api_base: api_base.trim_end_matches('/').to_string(),
        }
    }

    async fn call(&self, method: &str, body: &Value) -> Result<Value> {
        for attempt in 0..2 {
            let resp = self
                .http
                .post(format!("{}/{method}", self.api_base))
                .bearer_auth(&self.token)
                .json(body)
                .send()
                .await?;
            if resp.status().as_u16() == 429 && attempt == 0 {
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(1)
                    .min(30);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            if !resp.status().is_success() {
                return Err(anyhow!("slack {method}: HTTP {}", resp.status()));
            }
            let v: Value = resp.json().await?;
            if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
                let e = v
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown_error");
                return Err(anyhow!("slack {method}: {e}"));
            }
            return Ok(v);
        }
        Err(anyhow!("slack {method}: rate limited"))
    }

    /// `auth.test`: the bot's own user id.
    pub async fn whoami(&self) -> Result<String> {
        let v = self.call("auth.test", &json!({})).await?;
        Ok(v.get("user_id")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string())
    }
}

#[async_trait]
impl Transport for SlackTransport {
    fn name(&self) -> &str {
        "slack"
    }
    fn max_chars(&self) -> usize {
        MAX_CHARS
    }
    async fn send(&self, to: &ChatRef, text: &str) -> Result<Option<String>> {
        let mut body = json!({"channel": to.channel, "text": to_mrkdwn(text), "mrkdwn": true});
        if let Some(t) = &to.thread {
            body["thread_ts"] = json!(t);
        }
        let v = self.call("chat.postMessage", &body).await?;
        Ok(v.get("ts").and_then(|t| t.as_str()).map(String::from))
    }
    async fn edit(&self, to: &ChatRef, msg_id: &str, text: &str) -> Result<()> {
        self.call(
            "chat.update",
            &json!({"channel": to.channel, "ts": msg_id, "text": to_mrkdwn(text)}),
        )
        .await?;
        Ok(())
    }
    async fn send_approval(&self, to: &ChatRef, p: &ApprovalPrompt) -> Result<Option<String>> {
        let value = format!("{}:{}", p.request_id, p.nonce);
        let btn = |label: &str, action: &str, style: Option<&str>| {
            let mut b = json!({"type":"button","text":{"type":"plain_text","text":label},
                               "action_id":action,"value":value});
            if let Some(s) = style {
                b["style"] = json!(s);
            }
            b
        };
        let mut body = json!({
            "channel": to.channel,
            "text": p.text(),
            "blocks": [
                {"type":"section","text":{"type":"mrkdwn","text":format!(
                    "*Approval needed* `#{}`\n`{}` {}\n{}", p.request_id, escape(&p.tool),
                    escape(&p.summary).replace('`', "'"), escape(&p.reason))}},
                {"type":"actions","block_id":"dt_approval","elements":[
                    btn("Approve", ACTION_APPROVE, Some("primary")),
                    btn("Deny", ACTION_DENY, Some("danger")),
                    btn("Approve + trust chat", ACTION_TRUST, None)]}
            ]
        });
        if let Some(t) = &to.thread {
            body["thread_ts"] = json!(t);
        }
        let v = self.call("chat.postMessage", &body).await?;
        Ok(v.get("ts").and_then(|t| t.as_str()).map(String::from))
    }
}

// ---------------------------------------------------------------------------------------------
// inbound routes
// ---------------------------------------------------------------------------------------------

pub struct SlackIngress {
    driver: Arc<Driver>,
    signing_secret: String,
    bot_user: String,
}

impl SlackIngress {
    pub fn new(driver: Arc<Driver>, signing_secret: &str, bot_user: &str) -> Arc<Self> {
        Arc::new(Self {
            driver,
            signing_secret: signing_secret.into(),
            bot_user: bot_user.into(),
        })
    }

    fn verify(&self, req: &Request) -> Result<(), Response> {
        verify_signature(
            &self.signing_secret,
            req.header("x-slack-request-timestamp"),
            req.header("x-slack-signature"),
            &req.body,
            chrono::Utc::now().timestamp(),
        )
        .map_err(|why| Response::json(401, &json!({"ok": false, "error": why})))
    }

    pub async fn events(self: &Arc<Self>, req: Request) -> Response {
        if let Err(r) = self.verify(&req) {
            return r;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&req.body) else {
            return Response::json(400, &json!({"ok": false, "error": "invalid_json"}));
        };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("url_verification") => Response::json(
                200,
                &json!({"challenge": v.get("challenge").cloned().unwrap_or(Value::Null)}),
            ),
            Some("event_callback") => {
                // Slack redelivers when an ack is slow; the first delivery already ran.
                if req.header("x-slack-retry-num").is_some() {
                    return Response::empty(200).with_header("X-Slack-No-Retry", "1");
                }
                if let Some(inb) = parse_event(&v, &self.bot_user) {
                    let d = self.driver.clone();
                    tokio::spawn(async move { d.handle(inb).await });
                }
                Response::empty(200)
            }
            _ => Response::empty(200),
        }
    }

    pub async fn interactive(self: &Arc<Self>, req: Request) -> Response {
        if let Err(r) = self.verify(&req) {
            return r;
        }
        let payload = parse_form(req.body_str())
            .into_iter()
            .find(|(k, _)| k == "payload")
            .and_then(|(_, v)| serde_json::from_str::<Value>(&v).ok());
        match payload.as_ref().and_then(parse_interaction) {
            Some(inb) => {
                let d = self.driver.clone();
                tokio::spawn(async move { d.handle(inb).await });
                Response::empty(200)
            }
            None => Response::empty(200),
        }
    }
}

struct EventsRoute(Arc<SlackIngress>);
#[async_trait]
impl Handler for EventsRoute {
    async fn handle(&self, req: Request) -> Response {
        self.0.events(req).await
    }
}
struct InteractiveRoute(Arc<SlackIngress>);
#[async_trait]
impl Handler for InteractiveRoute {
    async fn handle(&self, req: Request) -> Response {
        self.0.interactive(req).await
    }
}

pub fn mount(router: Router, ingress: &Arc<SlackIngress>) -> Router {
    router
        .route(
            "POST",
            "/slack/events",
            Arc::new(EventsRoute(ingress.clone())),
        )
        .route(
            "POST",
            "/slack/interactive",
            Arc::new(InteractiveRoute(ingress.clone())),
        )
}

#[cfg(test)]
mod tests {
    use super::super::driver::tests::*;
    use super::super::http::tests::{raw, start};
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn signature_verification() {
        let body = b"token=x&payload=1";
        let ts = "1700000000";
        let sig = sign("shh", ts, body);
        assert_eq!(
            verify_signature("shh", Some(ts), Some(&sig), body, 1_700_000_100),
            Ok(())
        );
        assert!(verify_signature("shh", Some(ts), Some(&sig), body, 1_700_000_400).is_err());
        assert!(verify_signature("nope", Some(ts), Some(&sig), body, 1_700_000_100).is_err());
        assert!(verify_signature("shh", Some(ts), Some(&sig), b"x", 1_700_000_100).is_err());
        assert!(verify_signature("shh", None, None, body, 0).is_err());
        assert!(verify_signature("", Some(ts), Some(&sig), body, 1_700_000_100).is_err());
        assert!(verify_signature("shh", Some("abc"), Some(&sig), body, 0).is_err());
    }

    #[test]
    fn mrkdwn_conversion() {
        let md = "# Title\nSome **bold** and [link](https://x.io/a?b=1&c=2) & <tag>\n`**not bold**` ok\n```\n**raw** <x>\n```";
        let out = to_mrkdwn(md);
        assert!(out.contains("*Title*"));
        assert!(out.contains("*bold*") && !out.contains("**bold**"));
        assert!(out.contains("<https://x.io/a?b=1&amp;c=2|link>"), "{out}");
        assert!(out.contains("&amp; &lt;tag&gt;"));
        assert!(out.contains("`**not bold**`"));
        assert!(out.contains("**raw** &lt;x&gt;"));
    }

    #[test]
    fn inbound_text_cleanup() {
        assert_eq!(
            from_slack_text(
                "<@UBOT> look at <https://a.b/c|this> &amp; <https://d.e>",
                "UBOT"
            ),
            "look at this (https://a.b/c) & https://d.e"
        );
    }

    fn envelope(ev: Value) -> Value {
        json!({"type":"event_callback","event_id":"Ev1","event": ev})
    }

    #[test]
    fn parse_dm_channel_and_ignored_events() {
        let Some(Inbound::Message(dm)) = parse_event(
            &envelope(
                json!({"type":"message","channel":"D1","channel_type":"im","user":"U1","text":"hi","ts":"1.1"}),
            ),
            "UBOT",
        ) else {
            panic!()
        };
        assert!(dm.is_direct && dm.chat.thread.is_none() && !dm.mentioned);

        let Some(Inbound::Message(ch)) = parse_event(
            &envelope(
                json!({"type":"message","channel":"C1","channel_type":"channel","user":"U1","text":"<@UBOT> do it","ts":"2.2"}),
            ),
            "UBOT",
        ) else {
            panic!()
        };
        assert!(!ch.is_direct && ch.mentioned);
        assert_eq!(ch.chat.thread.as_deref(), Some("2.2"));
        assert_eq!(ch.text, "do it");

        let Some(Inbound::Message(th)) = parse_event(
            &envelope(
                json!({"type":"app_mention","channel":"C1","user":"U1","text":"<@UBOT> x","ts":"3.3","thread_ts":"2.2"}),
            ),
            "UBOT",
        ) else {
            panic!()
        };
        assert_eq!(th.chat.thread.as_deref(), Some("2.2"));
        assert!(th.mentioned);

        for ev in [
            json!({"type":"message","channel":"C1","user":"U1","text":"x","ts":"1","bot_id":"B1"}),
            json!({"type":"message","channel":"C1","user":"UBOT","text":"x","ts":"1"}),
            json!({"type":"message","subtype":"message_changed","channel":"C1","user":"U1","ts":"1"}),
            json!({"type":"reaction_added","user":"U1"}),
        ] {
            assert!(parse_event(&envelope(ev), "UBOT").is_none());
        }
    }

    #[test]
    fn parse_button_press() {
        let p = json!({"type":"block_actions","user":{"id":"U1"},"channel":{"id":"D1"},
            "actions":[{"action_id":"dt_trust","value":"7:abc123"}]});
        let Some(Inbound::Action(a)) = parse_interaction(&p) else {
            panic!()
        };
        assert_eq!(
            (a.request_id.as_str(), a.nonce.as_str(), a.decision),
            ("7", "abc123", Decision::Trust)
        );
        assert!(parse_interaction(&json!({"type":"view_submission"})).is_none());
        assert!(parse_interaction(
            &json!({"type":"block_actions","user":{"id":"U"},"channel":{"id":"C"},
            "actions":[{"action_id":"other","value":"1:2"}]})
        )
        .is_none());
    }

    /// Mock Slack Web API on localhost; records (method path, auth, body).
    type Rec = Arc<Mutex<Vec<(String, Option<String>, Value)>>>;
    struct MockSlack(Rec, Mutex<u32>);
    #[async_trait]
    impl Handler for MockSlack {
        async fn handle(&self, r: Request) -> Response {
            let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            self.0.lock().unwrap().push((
                r.path.clone(),
                r.header("authorization").map(String::from),
                body.clone(),
            ));
            if body.get("channel").and_then(|c| c.as_str()) == Some("CBAD") {
                return Response::json(200, &json!({"ok":false,"error":"channel_not_found"}));
            }
            if body.get("channel").and_then(|c| c.as_str()) == Some("CRATE") {
                let mut n = self.1.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    return Response::empty(429).with_header("Retry-After", "0");
                }
            }
            Response::json(200, &json!({"ok":true,"ts":"99.1","user_id":"UBOT"}))
        }
    }

    async fn mock() -> (
        String,
        Arc<Mutex<Vec<(String, Option<String>, Value)>>>,
        tokio::sync::watch::Sender<bool>,
    ) {
        let rec = Arc::new(Mutex::new(vec![]));
        let m: Arc<dyn Handler> = Arc::new(MockSlack(rec.clone(), Mutex::new(0)));
        let router = Router::new()
            .route("POST", "/chat.postMessage", m.clone())
            .route("POST", "/chat.update", m.clone())
            .route("POST", "/auth.test", m);
        let (addr, stop) = start(Arc::new(router)).await;
        (format!("http://{addr}"), rec, stop)
    }

    #[tokio::test]
    async fn transport_posts_threads_edits_and_reports_errors() {
        let (base, rec, _stop) = mock().await;
        let t = SlackTransport::new("xoxb-test", &base);
        assert_eq!(t.whoami().await.unwrap(), "UBOT");
        let id = t
            .send(&ChatRef::new("slack", "C1", Some("5.5")), "hi **there**")
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("99.1"));
        t.edit(&ChatRef::new("slack", "C1", None), "99.1", "edited")
            .await
            .unwrap();
        {
            let r = rec.lock().unwrap();
            assert_eq!(r[1].0, "/chat.postMessage");
            assert_eq!(r[1].1.as_deref(), Some("Bearer xoxb-test"));
            assert_eq!(r[1].2["thread_ts"], "5.5");
            assert_eq!(r[1].2["text"], "hi *there*");
            assert_eq!(r[2].0, "/chat.update");
            assert_eq!(r[2].2["ts"], "99.1");
        }
        let e = t
            .send(&ChatRef::new("slack", "CBAD", None), "x")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("channel_not_found"));
        // 429 with Retry-After: 0 is retried once.
        t.send(&ChatRef::new("slack", "CRATE", None), "x")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn approval_blocks_carry_nonce_in_button_value() {
        let (base, rec, _stop) = mock().await;
        let t = SlackTransport::new("xoxb-test", &base);
        let p = ApprovalPrompt {
            request_id: "4".into(),
            nonce: "n0nce".into(),
            tool: "bash".into(),
            summary: "rm -rf <x>".into(),
            reason: "ask".into(),
        };
        t.send_approval(&ChatRef::new("slack", "D1", None), &p)
            .await
            .unwrap();
        let r = rec.lock().unwrap();
        let els = &r[0].2["blocks"][1]["elements"];
        assert_eq!(els.as_array().unwrap().len(), 3);
        assert_eq!(els[0]["value"], "4:n0nce");
        assert_eq!(els[1]["action_id"], "dt_deny");
        assert!(r[0].2["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("&lt;x&gt;"));
    }

    fn signed(path: &str, body: &str, secret: &str, ts: i64) -> String {
        let ts = ts.to_string();
        format!(
            "POST {path} HTTP/1.1\r\nX-Slack-Request-Timestamp: {ts}\r\nX-Slack-Signature: {}\r\nContent-Length: {}\r\n\r\n{body}",
            sign(secret, &ts, body.as_bytes()), body.len()
        )
    }

    #[tokio::test]
    async fn ingress_end_to_end_events_and_buttons() {
        let runner = EchoRunner::new(false);
        let (d, mt) = setup(cfg_with("slack", &["U1"]), runner.clone(), "slack");
        let ing = SlackIngress::new(d.clone(), "shh", "UBOT");
        let (addr, _stop) = start(Arc::new(mount(Router::new(), &ing))).await;
        let now = chrono::Utc::now().timestamp();

        // Challenge handshake.
        let (st, b) = raw(
            addr,
            &signed(
                "/slack/events",
                r#"{"type":"url_verification","challenge":"abc"}"#,
                "shh",
                now,
            ),
        )
        .await;
        assert_eq!((st, b.contains("abc")), (200, true));
        // Bad signature and stale timestamp are rejected before any parsing.
        let (st, _) = raw(addr, &signed("/slack/events", "{}", "wrong", now)).await;
        assert_eq!(st, 401);
        let (st, _) = raw(addr, &signed("/slack/events", "{}", "shh", now - 1000)).await;
        assert_eq!(st, 401);

        // A DM from the allowlisted user runs a turn; a repeat (same ts) is deduped.
        let ev = r#"{"type":"event_callback","event":{"type":"message","channel":"D1","channel_type":"im","user":"U1","text":"hello","ts":"10.1"}}"#;
        for _ in 0..2 {
            let (st, _) = raw(addr, &signed("/slack/events", ev, "shh", now)).await;
            assert_eq!(st, 200);
        }
        for _ in 0..200 {
            if !mt.texts().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(mt.texts(), vec!["echo: hello"]);

        // Button press for an unknown request is acknowledged to the user, not crashed on.
        let payload = r#"{"type":"block_actions","user":{"id":"U1"},"channel":{"id":"D1"},"actions":[{"action_id":"dt_approve","value":"9:zzz"}]}"#;
        let form = format!(
            "payload={}",
            reqwest::Url::parse_with_params("http://x/", &[("p", payload)])
                .unwrap()
                .query()
                .unwrap()
                .trim_start_matches("p=")
        );
        let (st, _) = raw(addr, &signed("/slack/interactive", &form, "shh", now)).await;
        assert_eq!(st, 200);
        for _ in 0..200 {
            if mt.texts().len() > 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mt.texts()[1].contains("no longer open"), "{:?}", mt.texts());
    }
}
