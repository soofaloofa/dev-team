//! Outbound delivery shared by the unattended producers (cron, heartbeat): one inbox note plus,
//! when the route names a chat, a message through the messaging transports.
//!
//! Routes are strings so they fit a `<!-- deliver:... -->` tag, a cron job field or a CLI flag:
//! `inbox`, `silent`, `messaging` (owner DM on the first enabled transport), `slack[:CHANNEL[:THREAD]]`,
//! `telegram[:CHAT]`, `dashboard[:chat-N]`, `prompt:dashboard:chat-N`.
//!
//! A chat target must be the owner DM or one of the transport's `observe` channels; anything else
//! falls back to the owner DM and is audited as `heartbeat_channel_deliver`.
use crate::messaging::{ChatRef, MessagingConfig, Transport};
use crate::notify::{NewNote, Notifier, Priority};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration as CDuration, Utc};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Route {
    /// No explicit tag: resolved through `heartbeat.default_deliver`.
    Default,
    Inbox,
    Silent,
    /// Owner DM on the first enabled transport.
    Messaging,
    Chat {
        transport: String,
        channel: Option<String>,
        thread: Option<String>,
    },
    /// Dashboard chat slot `N` (the report is linked from the inbox note).
    Dashboard(Option<u32>),
    /// Inject the report as a prompt into dashboard chat slot `N`.
    PromptDashboard(u32),
}

fn slack_channel_ok(c: &str) -> bool {
    let b = c.as_bytes();
    b.len() >= 9
        && matches!(b[0], b'C' | b'G' | b'D')
        && b[1..]
            .iter()
            .all(|x| x.is_ascii_uppercase() || x.is_ascii_digit())
}

fn telegram_chat_ok(c: &str) -> bool {
    let n = c.strip_prefix('-').unwrap_or(c);
    (!n.is_empty() && n.chars().all(|x| x.is_ascii_digit()))
        || (c.starts_with('@')
            && c.len() > 2
            && c[1..].chars().all(|x| x.is_alphanumeric() || x == '_'))
}

fn chat_slot(s: &str) -> Result<u32> {
    s.strip_prefix("chat-")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| anyhow!("bad dashboard slot '{s}' (use chat-N)"))
}

impl Route {
    /// Parse and validate a route (`deliver:` prefix tolerated). Empty = [`Route::Default`].
    pub fn parse(s: &str) -> Result<Self> {
        let t = s.trim().trim_start_matches("deliver:").trim();
        let low = t.to_ascii_lowercase();
        match low.as_str() {
            "" | "default" => return Ok(Route::Default),
            "inbox" => return Ok(Route::Inbox),
            "silent" | "none" => return Ok(Route::Silent),
            "messaging" => return Ok(Route::Messaging),
            "dashboard" => return Ok(Route::Dashboard(None)),
            _ => {}
        }
        let mut parts = t.splitn(3, ':');
        let head = parts.next().unwrap_or("").to_ascii_lowercase();
        match head.as_str() {
            "slack" | "telegram" => {
                let channel = parts.next().filter(|c| !c.is_empty()).map(String::from);
                let thread = parts.next().filter(|c| !c.is_empty()).map(String::from);
                if let Some(c) = &channel {
                    let ok = if head == "slack" {
                        slack_channel_ok(c)
                    } else {
                        telegram_chat_ok(c)
                    };
                    if !ok {
                        bail!("bad {head} target '{c}'");
                    }
                }
                Ok(Route::Chat {
                    transport: head,
                    channel,
                    thread,
                })
            }
            "dashboard" => Ok(Route::Dashboard(Some(chat_slot(
                parts.next().unwrap_or(""),
            )?))),
            "prompt" => {
                let rest = t["prompt:".len()..].trim();
                let slot = rest
                    .strip_prefix("dashboard:")
                    .ok_or_else(|| anyhow!("bad target '{t}' (use prompt:dashboard:chat-N)"))?;
                Ok(Route::PromptDashboard(chat_slot(slot)?))
            }
            _ => bail!("unknown delivery target '{t}' (inbox|silent|messaging|slack[:ID]|telegram[:ID]|dashboard[:chat-N]|prompt:dashboard:chat-N)"),
        }
    }
}

/// Sends one chat message. The real one drives the Slack/Telegram transports; tests record.
#[async_trait]
pub trait ChatSender: Send + Sync {
    async fn send(&self, to: &ChatRef, text: &str) -> Result<()>;
}

/// Builds the transport from `messaging.toml` plus the bot token in the environment per send.
pub struct MessagingSender(pub MessagingConfig);

#[async_trait]
impl ChatSender for MessagingSender {
    async fn send(&self, to: &ChatRef, text: &str) -> Result<()> {
        let env = |v: &str| {
            std::env::var(v)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow!("{v} is not set"))
        };
        let t: Box<dyn Transport> = match to.transport.as_str() {
            "slack" => Box::new(crate::messaging::slack::SlackTransport::new(
                &env(&self.0.slack.bot_token_env)?,
                &self.0.slack.api_base,
            )),
            "telegram" => {
                let c = crate::messaging::telegram::TelegramClient::new(
                    &env(&self.0.telegram.bot_token_env)?,
                    &self.0.telegram.api_base,
                    std::time::Duration::from_secs(20),
                );
                Box::new(crate::messaging::telegram::TelegramTransport::new(
                    Arc::new(c),
                ))
            }
            o => bail!("no outbound transport '{o}'"),
        };
        for chunk in crate::messaging::chunk_text(text, t.max_chars()) {
            t.send(to, &chunk).await?;
        }
        Ok(())
    }
}

/// One report to deliver.
#[derive(Debug, Clone, Default)]
pub struct Post {
    pub source: String,
    pub key: Option<String>,
    pub title: String,
    pub body: String,
    pub priority: Priority,
    pub session: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Delivered {
    pub inbox: bool,
    /// `transport:channel` the message went to, when a chat was involved.
    pub chat: Option<String>,
    /// The requested target was refused and the owner DM was used instead.
    pub fell_back: bool,
}

pub struct Router {
    pub notifier: Notifier,
    pub chat: Arc<dyn ChatSender>,
    pub mcfg: MessagingConfig,
    /// What an untagged report does: `inbox` or `messaging`.
    pub default_deliver: String,
    pub sel: Option<crate::store::sel::Sel>,
}

impl Router {
    pub fn real() -> Self {
        let mcfg = MessagingConfig::load().unwrap_or_default();
        let cfg = crate::config::Config::load().unwrap_or_default();
        Self {
            notifier: Notifier::from_env(),
            chat: Arc::new(MessagingSender(mcfg.clone())),
            mcfg,
            default_deliver: cfg.heartbeat.default_deliver,
            sel: Some(crate::store::sel::Sel::default_location()),
        }
    }

    /// First enabled transport and its owner id.
    pub fn owner_dm(&self) -> Option<(String, String)> {
        ["slack", "telegram"].into_iter().find_map(|t| {
            let p = self.mcfg.policy(t)?;
            (p.enabled).then(|| p.owner_id().map(|o| (t.to_string(), o.to_string())))?
        })
    }

    fn target_allowed(&self, transport: &str, channel: &str) -> bool {
        self.mcfg.policy(transport).is_some_and(|p| {
            p.enabled && (p.owner_id() == Some(channel) || p.observe.iter().any(|c| c == channel))
        })
    }

    fn audit(&self, route: &Route, outcome: &str) {
        if let Some(sel) = &self.sel {
            let _ = sel.append(
                crate::store::sel::SecurityEvent::new(
                    "heartbeat_channel_deliver",
                    "deliver",
                    outcome,
                )
                .with_resources(&format!("{route:?}")),
            );
        }
    }

    fn resolve(&self, route: &Route) -> Route {
        match route {
            Route::Default if self.default_deliver.eq_ignore_ascii_case("messaging") => {
                Route::Messaging
            }
            Route::Default => Route::Inbox,
            r => r.clone(),
        }
    }

    pub async fn post(&self, route: &Route, p: &Post) -> Result<Delivered> {
        let route = self.resolve(route);
        let mut out = Delivered::default();
        if route == Route::Silent {
            return Ok(out);
        }
        let body = crate::redact::redact(&p.body);
        let mut note = NewNote {
            source: p.source.clone(),
            title: p.title.clone(),
            body: body.clone(),
            priority: p.priority,
            key: p.key.clone(),
            session: p.session.clone(),
            ..Default::default()
        };
        if let Route::Dashboard(Some(n)) | Route::PromptDashboard(n) = &route {
            note.group = Some(format!("dashboard:chat-{n}"));
        }
        self.notifier.emit(note)?;
        out.inbox = true;
        let (transport, channel, thread) = match &route {
            Route::Messaging => match self.owner_dm() {
                Some((t, o)) => (t, o, None),
                None => return Ok(out),
            },
            Route::Chat {
                transport,
                channel,
                thread,
            } => {
                let owner = self.mcfg.policy(transport).and_then(|p| p.owner_id());
                match channel.as_deref().or(owner) {
                    Some(c) if self.target_allowed(transport, c) => {
                        (transport.clone(), c.to_string(), thread.clone())
                    }
                    _ => match self.owner_dm() {
                        Some((t, o)) => {
                            self.audit(&route, "denied: owner DM used");
                            out.fell_back = true;
                            (t, o, None)
                        }
                        None => {
                            self.audit(&route, "denied: no owner configured");
                            bail!("no allowed chat target for {route:?} (inbox note written)");
                        }
                    },
                }
            }
            _ => return Ok(out),
        };
        let text = if p.title.is_empty() {
            body
        } else {
            format!("*{}*\n{}", p.title, body)
        };
        let to = ChatRef::new(&transport, &channel, thread.as_deref());
        self.chat.send(&to, &text).await?;
        out.chat = Some(format!("{transport}:{channel}"));
        Ok(out)
    }
}

/// Cron's delivery ladder: the job's route (default inbox), failures never silenced.
pub struct RouterSink(pub Router);

#[async_trait]
impl crate::cron::CronSink for RouterSink {
    async fn deliver(
        &self,
        job: &crate::cron::Job,
        kind: crate::cron::DeliveryKind,
        title: &str,
        body: &str,
    ) -> Result<()> {
        use crate::cron::DeliveryKind as K;
        let mut route = job
            .deliver
            .as_deref()
            .and_then(|r| Route::parse(r).ok())
            .unwrap_or(Route::Default);
        if kind == K::Result && job.hide_in_chat && !matches!(route, Route::Silent) {
            route = Route::Inbox;
        }
        if kind == K::Failure && route == Route::Silent {
            route = Route::Inbox;
        }
        let (priority, key) = match kind {
            K::Failure => (Priority::Critical, Some(format!("cron-fail:{}", job.id))),
            K::Result => (Priority::Default, Some(format!("cron:{}", job.id))),
            K::Reminder => (Priority::Default, None),
        };
        let session =
            (job.persistent_session && kind == K::Result).then(|| format!("cron-{}", job.id));
        self.0
            .post(
                &route,
                &Post {
                    source: "cron".into(),
                    key,
                    title: title.into(),
                    body: body.into(),
                    priority,
                    session,
                },
            )
            .await
            .map(|_| ())
    }
}

/// A cron store whose results and alerts flow through the real router, with probe support.
pub fn wire_cron(store: crate::cron::CronStore) -> crate::cron::CronStore {
    store
        .with_sink(Arc::new(RouterSink(Router::real())))
        .with_probe(Arc::new(crate::cron_probe::evaluate))
}

// ---------------------------------------------------------------------------------------------
// duplicate suppression

/// Hash of a result with volatile tokens (ISO timestamps, UUIDs, epoch numbers) stripped and
/// whitespace collapsed, so a job that only reports "as of <now>" still compares equal.
pub fn dedup_hash(text: &str) -> String {
    use std::sync::OnceLock;
    static RES: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}:?\d{2})?",
            r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            r"\b\d{10,13}\b",
        ]
        .iter()
        .map(|r| regex::Regex::new(r).unwrap())
        .collect()
    });
    let mut s = text.to_string();
    for r in res {
        s = r.replace_all(&s, "").into_owned();
    }
    let norm = s.split_whitespace().collect::<Vec<_>>().join(" ");
    hex::encode(&Sha256::digest(norm.as_bytes())[..8])
}

/// Re-post an unchanged result at least this often.
pub const REPOST_AFTER: CDuration = CDuration::hours(24);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dedup {
    /// First or changed result.
    Post,
    /// Same result seen `times` in a row, re-posted after the quiet period.
    Repost {
        times: u32,
    },
    Suppress,
}

/// Decide what to do with a result hashing to `hash`, given the last posted state. Returns the
/// verdict and the new `(hash, consecutive count, last_posted_at)` to store.
pub fn dedup_step(
    prev_hash: Option<&str>,
    prev_count: u32,
    prev_posted: Option<DateTime<Utc>>,
    hash: &str,
    now: DateTime<Utc>,
) -> (Dedup, (String, u32, Option<DateTime<Utc>>)) {
    if prev_hash != Some(hash) {
        return (Dedup::Post, (hash.into(), 1, Some(now)));
    }
    let count = prev_count.saturating_add(1);
    let due = prev_posted.is_none_or(|t| now - t >= REPOST_AFTER);
    if due {
        (
            Dedup::Repost { times: count },
            (hash.into(), count, Some(now)),
        )
    } else {
        (Dedup::Suppress, (hash.into(), count, prev_posted))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct Rec(pub Mutex<Vec<(ChatRef, String)>>, pub bool);
    #[async_trait]
    impl ChatSender for Rec {
        async fn send(&self, to: &ChatRef, text: &str) -> Result<()> {
            if self.1 {
                bail!("down");
            }
            self.0.lock().unwrap().push((to.clone(), text.into()));
            Ok(())
        }
    }

    pub fn router(dir: &std::path::Path, chat: Arc<Rec>) -> Router {
        let mut m = MessagingConfig::default();
        m.slack.policy.enabled = true;
        m.slack.policy.allow = vec!["U00000001".into()];
        m.slack.policy.observe = vec!["C00000042".into()];
        Router {
            notifier: Notifier::new(dir.join("inbox.json")),
            chat,
            mcfg: m,
            default_deliver: "inbox".into(),
            sel: Some(crate::store::sel::Sel::at(dir.join("sel"))),
        }
    }

    #[test]
    fn route_parsing_validates() {
        assert_eq!(Route::parse("").unwrap(), Route::Default);
        assert_eq!(Route::parse("deliver:silent").unwrap(), Route::Silent);
        assert_eq!(
            Route::parse("slack:C0123ABCD:1.2").unwrap(),
            Route::Chat {
                transport: "slack".into(),
                channel: Some("C0123ABCD".into()),
                thread: Some("1.2".into())
            }
        );
        assert_eq!(
            Route::parse("dashboard:chat-3").unwrap(),
            Route::Dashboard(Some(3))
        );
        assert_eq!(
            Route::parse("prompt:dashboard:chat-0").unwrap(),
            Route::PromptDashboard(0)
        );
        assert!(Route::parse("garbage").is_err());
        assert!(Route::parse("slack:not-a-channel").is_err());
        // A member id would resolve to an IM; only channel ids are routable.
        assert!(Route::parse("slack:U0123ABCD").is_err());
        assert!(Route::parse("slack:W0123ABCD").is_err());
        assert!(Route::parse("slack:G0123ABCD").is_ok());
        assert!(Route::parse("dashboard:foo").is_err());
        assert!(Route::parse("prompt:slack:C0123ABCD").is_err());
    }

    #[test]
    fn hash_ignores_timestamps_uuids_and_epochs() {
        let a =
            "built at 2026-01-02T03:04:05Z id 123e4567-e89b-12d3-a456-426614174000 t=1767323045 ok";
        let b = "built at 2026-02-09 11:00:00 id 223e4567-e89b-12d3-a456-426614174999 t=1800000000   ok";
        assert_eq!(dedup_hash(a), dedup_hash(b));
        assert_ne!(dedup_hash(a), dedup_hash("built failed"));
    }

    #[test]
    fn dedup_ladder() {
        let t0 = Utc::now();
        let (v, (h, n, at)) = dedup_step(None, 0, None, "a", t0);
        assert_eq!(v, Dedup::Post);
        let (v, (h, n, at)) = dedup_step(Some(&h), n, at, "a", t0 + CDuration::hours(1));
        assert_eq!((v, n), (Dedup::Suppress, 2));
        assert_eq!(at, Some(t0));
        let (v, (_, n, _)) = dedup_step(Some(&h), n, at, "a", t0 + CDuration::hours(25));
        assert_eq!((v, n), (Dedup::Repost { times: 3 }, 3));
        let (v, (_, n, _)) = dedup_step(Some(&h), n, at, "b", t0);
        assert_eq!((v, n), (Dedup::Post, 1));
    }

    #[tokio::test]
    async fn router_inbox_chat_and_fallback() {
        let d = tempfile::tempdir().unwrap();
        let chat = Arc::new(Rec::default());
        let r = router(d.path(), chat.clone());
        let p = Post {
            source: "cron".into(),
            title: "job".into(),
            body: "hello".into(),
            ..Default::default()
        };
        // inbox only
        let o = r.post(&Route::Default, &p).await.unwrap();
        assert!(o.inbox && o.chat.is_none());
        // allowed observe channel
        let o = r
            .post(&Route::parse("slack:C00000042").unwrap(), &p)
            .await
            .unwrap();
        assert_eq!(o.chat.as_deref(), Some("slack:C00000042"));
        // denied channel falls back to the owner DM and is audited
        let o = r
            .post(&Route::parse("slack:C99999999").unwrap(), &p)
            .await
            .unwrap();
        assert!(o.fell_back);
        assert_eq!(o.chat.as_deref(), Some("slack:U00000001"));
        let sent = chat.0.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].1.contains("hello"));
        let ev = r.sel.as_ref().unwrap().recent(5).unwrap();
        assert!(ev
            .iter()
            .any(|e| e.event_type == "heartbeat_channel_deliver"));
        assert_eq!(r.notifier.list(false).unwrap().len(), 3);
    }

    #[tokio::test]
    async fn chat_failure_is_an_error_but_inbox_is_written() {
        let d = tempfile::tempdir().unwrap();
        let r = router(d.path(), Arc::new(Rec(Default::default(), true)));
        let p = Post {
            source: "cron".into(),
            title: "t".into(),
            body: "b".into(),
            ..Default::default()
        };
        assert!(r.post(&Route::Messaging, &p).await.is_err());
        assert_eq!(r.notifier.list(false).unwrap().len(), 1);
        assert!(r.post(&Route::Silent, &p).await.unwrap() == Delivered::default());
    }
}
