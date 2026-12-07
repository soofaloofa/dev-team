//! App notifications: a local inbox plus optional desktop toast and webhook sinks.
//!
//! Port of the notification-producer half of KiroCrew's app-notifications for a single-user terminal
//! product. Producers (monitor wakes, blind-watch alerts, cron/task failures) call
//! [`Notifier::emit`]; every note is redacted, bounded, rate-limited per source, stored in the inbox
//! (`~/.dev-team/notifications.json`, file-locked) and fanned out to sinks:
//!
//! * inbox: always (unread/ack/unack/clear, TTL expiry, keyed notes that update or dismiss in place);
//! * desktop toast: `osascript` on macOS, `notify-send` on Linux, for `default`/`critical` priority
//!   (`passive` notes land in the inbox only). `DEV_TEAM_NOTIFY_OS=0` disables it;
//! * webhook: `DEV_TEAM_NOTIFY_WEBHOOK=<http(s) url>` receives each delivered note as JSON.
//!
//! The OS notifier and the webhook are behind traits/URLs so tests never touch a desktop or network.
use crate::store::{atomic_write, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_TITLE: usize = 120;
const MAX_BODY: usize = 2000;
const MAX_NOTES: usize = 500;
const PREVIEW_CHARS: usize = 140;
/// Per-source token bucket: a burst, then one token per refill interval.
const RATE_BURST: f64 = 10.0;
const RATE_REFILL_SECS: f64 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Critical,
    #[default]
    Default,
    Passive,
}

impl Priority {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "critical" => Ok(Self::Critical),
            "default" | "" => Ok(Self::Default),
            "passive" => Ok(Self::Passive),
            o => bail!("unknown priority `{o}` (critical|default|passive)"),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Default => "default",
            Self::Passive => "passive",
        }
    }
}

/// What a producer supplies.
#[derive(Debug, Clone, Default)]
pub struct NewNote {
    /// Producing subsystem, e.g. `monitor:gh-pr`, `cron`, `irq`.
    pub source: String,
    pub title: String,
    pub body: String,
    pub priority: Priority,
    /// A note with the same `(source, key)` replaces the earlier one (an updated status line).
    pub key: Option<String>,
    /// Notes sharing a group collapse in the inbox listing.
    pub group: Option<String>,
    /// `https://...` or `session:<id>`; anything else is dropped.
    pub url: Option<String>,
    pub ttl_secs: Option<u64>,
    /// Link back to the session that published/should handle it.
    pub session: Option<String>,
    /// Buttons shown with the note; urls must be dashboard-internal (`/...` or `session:<id>`).
    pub actions: Vec<NoteAction>,
    pub icon: Option<String>,
    /// Small producer-defined payload (capped at 2000 serialized chars).
    pub meta: Option<serde_json::Value>,
}

/// One button on a note. A url-less action is stored but not rendered as a link.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NoteAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub url: Option<String>,
}

/// Payload caps (a producer that exceeds one is refused, and its rate-limit token refunded).
pub const MAX_SHORT_STRING: usize = 200;
pub const MAX_ACTIONS: usize = 5;
pub const MAX_ACTION_FIELD: usize = 80;
pub const MAX_META_CHARS: usize = 2000;

fn dashboard_internal(u: &str) -> bool {
    let u = u.trim();
    (u.starts_with('/') && !u.starts_with("//") && !u.contains("://")) || u.starts_with("session:")
}

/// Check a producer payload against the caps; returns the cleaned actions.
fn validate_payload(n: &NewNote) -> Result<Vec<NoteAction>> {
    if n.title.chars().count() > MAX_BODY || n.body.chars().count() > MAX_BODY * 10 {
        bail!("notification title/body too long");
    }
    for (what, v) in [
        ("key", &n.key),
        ("group", &n.group),
        ("session", &n.session),
        ("icon", &n.icon),
    ] {
        if v.as_deref()
            .is_some_and(|v| v.chars().count() > MAX_SHORT_STRING)
        {
            bail!("notification {what} is longer than {MAX_SHORT_STRING} characters");
        }
    }
    if n.actions.len() > MAX_ACTIONS {
        bail!("a notification takes at most {MAX_ACTIONS} actions");
    }
    if let Some(m) = &n.meta {
        if m.to_string().chars().count() > MAX_META_CHARS {
            bail!("notification meta is longer than {MAX_META_CHARS} characters");
        }
    }
    let mut out = vec![];
    for a in &n.actions {
        let (id, label) = (a.id.trim(), a.label.trim());
        if id.is_empty() || label.is_empty() {
            bail!("every action needs an id and a label");
        }
        if id.chars().count() > MAX_ACTION_FIELD || label.chars().count() > MAX_ACTION_FIELD {
            bail!("action id/label longer than {MAX_ACTION_FIELD} characters");
        }
        out.push(NoteAction {
            id: clean(id, MAX_ACTION_FIELD),
            label: clean(label, MAX_ACTION_FIELD),
            url: a
                .url
                .as_deref()
                .filter(|u| dashboard_internal(u) && !u.chars().any(|c| c.is_control() || c == ' '))
                .map(|u| crate::redact::redact(u.trim())),
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    /// RFC 3339 UTC creation time; also the note's id.
    pub ts: String,
    pub source: String,
    pub title: String,
    pub body: String,
    pub priority: Priority,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub acked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<NoteAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

impl Note {
    /// Plain-text single-line preview: markdown markers, code fences and newlines flattened.
    pub fn preview(&self) -> String {
        plain_preview(&self.body, PREVIEW_CHARS)
    }
    /// Only passive notes carrying a TTL age out; default and critical notes stay until dismissed.
    fn expired(&self, now: DateTime<Utc>) -> bool {
        self.priority == Priority::Passive
            && self
                .expires_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|t| t.with_timezone(&Utc) <= now)
    }
}

/// Flatten markdown-ish text into a one-line preview of at most `max` chars.
pub fn plain_preview(text: &str, max: usize) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("```") || l.is_empty() {
            continue;
        }
        let l = l.trim_start_matches(['#', '>', '-', '*', ' ']);
        let l: String = l
            .chars()
            .filter(|c| !matches!(c, '`' | '*' | '_'))
            .collect();
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(l.trim());
    }
    let n = out.chars().count();
    if n > max {
        format!(
            "{}...",
            out.chars().take(max.saturating_sub(3)).collect::<String>()
        )
    } else {
        out
    }
}

fn clean(s: &str, max: usize) -> String {
    let red = crate::redact::redact(s);
    let stripped: String = red
        .chars()
        .map(|c| {
            if c != '\n' && c != '\t' && (c.is_control()) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let t = stripped.trim();
    if t.chars().count() > max {
        format!(
            "{}...",
            t.chars().take(max.saturating_sub(3)).collect::<String>()
        )
    } else {
        t.to_string()
    }
}

fn safe_url(u: &str) -> Option<String> {
    let u = u.trim();
    ((u.starts_with("https://") || u.starts_with("http://") || u.starts_with("session:"))
        && !u.chars().any(|c| c.is_control() || c == ' '))
    .then(|| crate::redact::redact(u))
}

/// A desktop toast backend.
pub trait OsToast: Send + Sync {
    fn toast(&self, title: &str, body: &str, priority: Priority) -> Result<()>;
}

/// `osascript` on macOS, `notify-send` on Linux; an error elsewhere (callers ignore it).
pub struct SystemToast;

/// Escape for embedding inside an AppleScript double-quoted string.
pub fn applescript_quote(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn toast_command(title: &str, body: &str, priority: Priority) -> Option<(String, Vec<String>)> {
    if cfg!(target_os = "macos") {
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            applescript_quote(body),
            applescript_quote(title)
        );
        Some(("osascript".into(), vec!["-e".into(), script]))
    } else if cfg!(target_os = "linux") {
        let urgency = if priority == Priority::Critical {
            "critical"
        } else {
            "normal"
        };
        // `--` keeps a title starting with `-` from being read as an option.
        Some((
            "notify-send".into(),
            vec![
                "-u".into(),
                urgency.into(),
                "-a".into(),
                "dev-team".into(),
                "--".into(),
                title.into(),
                body.into(),
            ],
        ))
    } else {
        None
    }
}

impl OsToast for SystemToast {
    fn toast(&self, title: &str, body: &str, priority: Priority) -> Result<()> {
        let (bin, args) = toast_command(title, body, priority)
            .ok_or_else(|| anyhow!("no desktop notifier on this platform"))?;
        let st = std::process::Command::new(&bin)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| format!("spawn {bin}"))?;
        if !st.success() {
            bail!("{bin} exited {st}");
        }
        Ok(())
    }
}

pub fn inbox_file() -> PathBuf {
    crate::paths::home().join("notifications.json")
}

/// Which sinks may fire: a priority floor, an explicit mute and daily quiet hours. The inbox is
/// never affected.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub min: Option<Priority>,
    pub mute_until: Option<DateTime<Utc>>,
    /// Local `(from, to)` window; may wrap midnight.
    pub quiet: Option<(chrono::NaiveTime, chrono::NaiveTime)>,
    pub chat_sinks: Vec<String>,
}

fn rank(p: Priority) -> u8 {
    match p {
        Priority::Passive => 0,
        Priority::Default => 1,
        Priority::Critical => 2,
    }
}

/// `22:00-07:00` -> a window; None for an empty or malformed value.
pub fn parse_quiet_hours(s: &str) -> Option<(chrono::NaiveTime, chrono::NaiveTime)> {
    let (a, b) = s.trim().split_once('-')?;
    let t = |x: &str| chrono::NaiveTime::parse_from_str(x.trim(), "%H:%M").ok();
    Some((t(a)?, t(b)?))
}

impl Policy {
    pub fn from_config(c: &crate::config::NotificationsCfg) -> Self {
        Self {
            min: Priority::parse(&c.min_priority)
                .ok()
                .filter(|p| *p != Priority::Passive),
            mute_until: DateTime::parse_from_rfc3339(c.mute_until.trim())
                .ok()
                .map(|d| d.with_timezone(&Utc)),
            quiet: parse_quiet_hours(&c.quiet_hours),
            chat_sinks: c.sinks.iter().map(|s| s.to_ascii_lowercase()).collect(),
        }
    }

    /// Whether a note of priority `p` at `now` is kept out of the toast/webhook/chat sinks.
    pub fn suppresses(&self, p: Priority, now: DateTime<Utc>) -> bool {
        if self.mute_until.is_some_and(|m| now < m) {
            return true;
        }
        if self.min.is_some_and(|m| rank(p) < rank(m)) {
            return true;
        }
        if let Some((from, to)) = self.quiet {
            let t = now.with_timezone(&chrono::Local).time();
            let inside = if from <= to {
                t >= from && t < to
            } else {
                t >= from || t < to
            };
            if inside && p != Priority::Critical {
                return true;
            }
        }
        false
    }
}

pub struct Notifier {
    file: PathBuf,
    os: Option<Arc<dyn OsToast>>,
    webhook: Option<String>,
    buckets: Mutex<HashMap<String, (f64, f64)>>,
    policy: Policy,
}

impl Notifier {
    /// Inbox only (no toast, no webhook).
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self {
            file: file.into(),
            os: None,
            webhook: None,
            buckets: Default::default(),
            policy: Policy::default(),
        }
    }
    pub fn with_policy(mut self, p: Policy) -> Self {
        self.policy = p;
        self
    }
    /// Default location with sinks from the environment.
    pub fn from_env() -> Self {
        let mut n = Self::new(inbox_file());
        let cfg = crate::config::Config::load()
            .map(|c| c.notifications)
            .unwrap_or_default();
        n.policy = Policy::from_config(&cfg);
        if std::env::var("DEV_TEAM_NOTIFY_OS")
            .map(|v| v != "0")
            .unwrap_or(cfg.os)
        {
            n.os = Some(Arc::new(SystemToast));
        }
        n.webhook = std::env::var("DEV_TEAM_NOTIFY_WEBHOOK")
            .ok()
            .or_else(|| Some(cfg.webhook.clone()))
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"));
        n
    }
    pub fn with_os(mut self, os: Arc<dyn OsToast>) -> Self {
        self.os = Some(os);
        self
    }
    pub fn with_webhook(mut self, url: impl Into<String>) -> Self {
        self.webhook = Some(url.into());
        self
    }
    pub fn path(&self) -> &Path {
        &self.file
    }

    fn load(&self) -> Result<Vec<Note>> {
        match std::fs::read_to_string(&self.file) {
            Ok(s) if s.trim().is_empty() => Ok(vec![]),
            // A corrupt inbox must not stop producers: start fresh rather than fail every emit.
            Ok(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
    fn update<T>(&self, f: impl FnOnce(&mut Vec<Note>) -> Result<T>) -> Result<T> {
        let _g = FileLock::acquire(&self.file)?;
        let mut notes = self.load()?;
        let out = f(&mut notes)?;
        atomic_write(&self.file, serde_json::to_string_pretty(&notes)?.as_bytes())?;
        Ok(out)
    }

    fn take_token(&self, source: &str, now: f64) -> bool {
        let mut b = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let (tokens, last) = b.entry(source.to_string()).or_insert((RATE_BURST, now));
        let refilled = (*tokens + ((now - *last).max(0.0) / RATE_REFILL_SECS)).min(RATE_BURST);
        *last = now;
        if refilled >= 1.0 {
            *tokens = refilled - 1.0;
            true
        } else {
            *tokens = refilled;
            false
        }
    }

    /// Emit a note to the inbox and the OS toast. Errors only for an invalid note or a rate-limited
    /// source; a failing toast never fails the emit.
    pub fn emit(&self, n: NewNote) -> Result<Note> {
        self.emit_at(Utc::now(), n)
    }

    pub fn emit_at(&self, now: DateTime<Utc>, n: NewNote) -> Result<Note> {
        let source = clean(&n.source, 80);
        let title = clean(&n.title, MAX_TITLE);
        if source.is_empty() || title.is_empty() {
            bail!("a notification needs a source and a title");
        }
        // Validate before spending a token so a refused payload costs the producer nothing.
        let actions = validate_payload(&n)?;
        if !self.take_token(&source, now.timestamp_millis() as f64 / 1000.0) {
            bail!("notification rate limit exceeded for source `{source}`");
        }
        let note = Note {
            ts: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            source: source.clone(),
            title,
            body: clean(&n.body, MAX_BODY),
            priority: n.priority,
            key: n
                .key
                .as_deref()
                .map(|k| clean(k, 120))
                .filter(|k| !k.is_empty()),
            group: n
                .group
                .as_deref()
                .map(|k| clean(k, 120))
                .filter(|k| !k.is_empty()),
            url: n.url.as_deref().and_then(safe_url),
            session: n
                .session
                .as_deref()
                .map(|k| clean(k, 120))
                .filter(|k| !k.is_empty()),
            expires_at: n.ttl_secs.filter(|s| *s > 0).map(|s| {
                (now + chrono::Duration::seconds(s.min(i64::MAX as u64 / 4) as i64))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            }),
            acked: false,
            actions,
            icon: n
                .icon
                .as_deref()
                .map(|k| clean(k, MAX_SHORT_STRING))
                .filter(|k| !k.is_empty()),
            meta: n.meta.clone(),
        };
        let stored = note.clone();
        self.update(move |notes| {
            notes.retain(|x| !x.expired(now));
            if let Some(k) = &stored.key {
                notes.retain(|x| !(x.source == stored.source && x.key.as_ref() == Some(k)));
            }
            notes.push(stored);
            let over = notes.len().saturating_sub(MAX_NOTES);
            notes.drain(..over);
            Ok(())
        })?;
        if note.priority != Priority::Passive && !self.policy.suppresses(note.priority, now) {
            if let Some(os) = &self.os {
                if let Err(e) = os.toast(&note.title, &note.preview(), note.priority) {
                    tracing::debug!("notify: desktop toast failed: {e:#}");
                }
            }
        }
        Ok(note)
    }

    /// [`emit`](Self::emit) plus the webhook sink. A webhook failure is logged, never returned.
    pub async fn emit_all(&self, n: NewNote) -> Result<Note> {
        let note = self.emit(n)?;
        if self.policy.suppresses(note.priority, Utc::now()) {
            return Ok(note);
        }
        if let Some(url) = &self.webhook {
            if let Err(e) = post_webhook(url, &note).await {
                tracing::warn!("notify: webhook delivery failed: {e:#}");
            }
        }
        // Chat sinks DM the configured owner through the messaging transports.
        if !self.policy.chat_sinks.is_empty() {
            let mcfg = crate::messaging::MessagingConfig::load().unwrap_or_default();
            let sender = crate::delivery::MessagingSender(mcfg.clone());
            for t in &self.policy.chat_sinks {
                let Some(owner) = mcfg
                    .policy(t)
                    .filter(|p| p.enabled)
                    .and_then(|p| p.owner_id())
                else {
                    continue;
                };
                let text = format!("*{}*\n{}", note.title, note.body);
                let to = crate::messaging::ChatRef::new(t, owner, None);
                if let Err(e) = crate::delivery::ChatSender::send(&sender, &to, &text).await {
                    tracing::warn!("notify: {t} delivery failed: {e:#}");
                }
            }
        }
        Ok(note)
    }

    /// Unexpired notes, oldest first. `unread_only` filters acknowledged ones.
    pub fn list(&self, unread_only: bool) -> Result<Vec<Note>> {
        let _g = FileLock::acquire(&self.file)?;
        let now = Utc::now();
        Ok(self
            .load()?
            .into_iter()
            .filter(|n| !n.expired(now) && !(unread_only && n.acked))
            .collect())
    }
    pub fn unread(&self) -> Result<usize> {
        Ok(self.list(true)?.len())
    }
    /// Acknowledge (or un-acknowledge) the note whose id starts with `ts_prefix`; None = all.
    pub fn set_acked(&self, ts_prefix: Option<&str>, acked: bool) -> Result<usize> {
        self.update(|notes| {
            let mut n = 0;
            for x in notes.iter_mut() {
                if ts_prefix.is_none_or(|p| x.ts.starts_with(p)) && x.acked != acked {
                    x.acked = acked;
                    n += 1;
                }
            }
            Ok(n)
        })
    }
    /// Remove the keyed note `(source, key)` (a status that no longer applies).
    pub fn dismiss_key(&self, source: &str, key: &str) -> Result<bool> {
        self.update(|notes| {
            let before = notes.len();
            notes.retain(|x| !(x.source == source && x.key.as_deref() == Some(key)));
            Ok(notes.len() != before)
        })
    }
    /// Delete notes: only acknowledged ones, or everything.
    pub fn clear(&self, acked_only: bool) -> Result<usize> {
        self.update(|notes| {
            let before = notes.len();
            notes.retain(|x| acked_only && !x.acked);
            Ok(before - notes.len())
        })
    }
}

/// POST the note as JSON to an http(s) webhook with a short timeout.
pub async fn post_webhook(url: &str, note: &Note) -> Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("webhook must be http(s)");
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let r = client.post(url).json(note).send().await?;
    if !r.status().is_success() {
        bail!("webhook answered {}", r.status());
    }
    Ok(())
}

/// Best-effort emit with the environment's sinks; never fails the caller.
pub async fn emit_quiet(n: NewNote) {
    let notifier = Notifier::from_env();
    if let Err(e) = notifier.emit_all(n).await {
        tracing::debug!("notify: {e:#}");
    }
}

// ---------------------------------------------------------------------------------------------
// CLI

#[derive(Subcommand, Debug, Clone)]
pub enum NotifyCmd {
    /// List notifications (unread by default).
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Send a notification through the configured sinks.
    Send {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long, default_value = "default")]
        priority: String,
        /// Replaces an earlier note with the same key.
        #[arg(long)]
        key: Option<String>,
        #[arg(long, default_value = "cli")]
        source: String,
        /// Notes sharing a group collapse in the inbox listing.
        #[arg(long)]
        group: Option<String>,
        /// `https://...` or `session:<id>` link.
        #[arg(long)]
        url: Option<String>,
        /// Seconds until a passive note expires.
        #[arg(long)]
        ttl: Option<u64>,
        /// Session to link back to.
        #[arg(long)]
        session: Option<String>,
    },
    /// Remove the keyed note `(source, key)`.
    Dismiss {
        #[arg(long)]
        source: String,
        #[arg(long)]
        key: String,
    },
    /// Acknowledge one note (timestamp prefix) or `--all`.
    Ack {
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Mark a note unread again.
    Unack { id: String },
    /// Silence toasts, webhook and chat sinks for a while (`2h`, `30m`); the inbox keeps filling.
    Mute {
        /// Duration, e.g. `2h` or `90m`.
        #[arg(long = "for", default_value = "1h")]
        duration: String,
    },
    /// End a mute.
    Unmute,
    /// Delete notes (acknowledged ones with `--acked`, otherwise all).
    Clear {
        #[arg(long)]
        acked: bool,
    },
}

// -- agent-facing tool (served by `dev-team mcp`) ----------------------------------------------------

pub fn tool_specs() -> Vec<crate::types::ToolSpec> {
    vec![crate::types::ToolSpec {
        name: "notify".into(),
        description: "Tell the person something worth interrupting for: lands in the local inbox and, for default/critical priority, a desktop notification. Use sparingly (rate limited). A repeated `key` updates the earlier note in place.".into(),
        input_schema: serde_json::json!({"type":"object","properties":{
            "title":{"type":"string"},
            "body":{"type":"string"},
            "priority":{"type":"string","description":"critical | default | passive"},
            "key":{"type":"string","description":"replaces an earlier note with the same key"},
            "session":{"type":"string","description":"session to link back to"},
            "group":{"type":"string","description":"notes sharing a group collapse in the inbox"},
            "url":{"type":"string","description":"https:// or session:<id> link"},
            "ttl":{"type":"integer","description":"seconds until a passive note expires"},
            "actions":{"type":"array","description":"buttons: {id,label,url?}; url must be dashboard-internal (/path or session:<id>)","items":{"type":"object"}}
        },"required":["title"]}),
    }]
}

/// Handle the `notify` tool. `None` means the name is not a notification tool.
pub async fn tool_call(name: &str, args: &serde_json::Value) -> Option<Result<String>> {
    if name != "notify" {
        return None;
    }
    let s = |k: &str| {
        args.get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|v| !v.trim().is_empty())
    };
    Some(
        async {
            let n = Notifier::from_env()
                .emit_all(NewNote {
                    source: "agent".into(),
                    title: s("title")
                        .ok_or_else(|| anyhow!("missing required argument 'title'"))?,
                    body: s("body").unwrap_or_default(),
                    priority: Priority::parse(&s("priority").unwrap_or_default())?,
                    key: s("key"),
                    session: s("session"),
                    group: s("group"),
                    url: s("url"),
                    ttl_secs: args.get("ttl").and_then(|v| v.as_u64()),
                    actions: args
                        .get("actions")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .map(|x| NoteAction {
                                    id: x["id"].as_str().unwrap_or("").into(),
                                    label: x["label"].as_str().unwrap_or("").into(),
                                    url: x["url"].as_str().map(String::from),
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    ..Default::default()
                })
                .await?;
            Ok(format!("notified ({})", n.ts))
        }
        .await,
    )
}

pub fn render(notes: &[Note]) -> String {
    if notes.is_empty() {
        return "no notifications".into();
    }
    notes
        .iter()
        .map(|n| {
            format!(
                "{} {} [{}] {} - {}{}",
                if n.acked { " " } else { "*" },
                n.ts,
                n.priority.as_str(),
                n.title,
                n.preview(),
                n.session
                    .as_ref()
                    .map(|s| format!(" (session {s})"))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub async fn run_cmd(cmd: NotifyCmd) -> Result<String> {
    let n = Notifier::from_env();
    run_with(&n, cmd).await
}

pub async fn run_with(n: &Notifier, cmd: NotifyCmd) -> Result<String> {
    Ok(match cmd {
        NotifyCmd::List { all, json } => {
            let notes = n.list(!all)?;
            if json {
                serde_json::to_string_pretty(&notes)?
            } else {
                render(&notes)
            }
        }
        NotifyCmd::Send {
            title,
            body,
            priority,
            key,
            source,
            group,
            url,
            ttl,
            session,
        } => {
            let note = n
                .emit_all(NewNote {
                    source,
                    title,
                    body,
                    priority: Priority::parse(&priority)?,
                    key,
                    group,
                    url,
                    ttl_secs: ttl,
                    session,
                    ..Default::default()
                })
                .await?;
            format!("sent {}", note.ts)
        }
        NotifyCmd::Dismiss { source, key } => {
            if n.dismiss_key(&source, &key)? {
                format!("dismissed {source}/{key}")
            } else {
                format!("no note {source}/{key}")
            }
        }
        NotifyCmd::Ack { id, all } => {
            if id.is_none() && !all {
                bail!("give a note id or --all");
            }
            format!(
                "acknowledged {}",
                n.set_acked(id.as_deref().filter(|_| !all), true)?
            )
        }
        NotifyCmd::Unack { id } => format!("marked {} unread", n.set_acked(Some(&id), false)?),
        NotifyCmd::Clear { acked } => format!("removed {}", n.clear(acked)?),
        NotifyCmd::Mute { duration } => {
            let d = crate::cron::parse_duration(&duration)?;
            let until = (Utc::now() + d).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            crate::config_layers::set_key(
                &crate::paths::config_file(),
                "notifications.mute_until",
                &until,
            )?;
            format!("muted until {until}")
        }
        NotifyCmd::Unmute => {
            crate::config_layers::set_key(
                &crate::paths::config_file(),
                "notifications.mute_until",
                "",
            )?;
            "unmuted".to_string()
        }
    })
}

/// Test double recording the toasts it was asked to show.
#[cfg(test)]
pub(crate) struct RecordingToast(pub Mutex<Vec<(String, String, Priority)>>);
#[cfg(test)]
impl OsToast for RecordingToast {
    fn toast(&self, title: &str, body: &str, p: Priority) -> Result<()> {
        self.0.lock().unwrap().push((title.into(), body.into(), p));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(s: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + s, 0).unwrap()
    }
    fn nn(title: &str) -> NewNote {
        NewNote {
            source: "test".into(),
            title: title.into(),
            body: "body".into(),
            ..Default::default()
        }
    }
    fn notifier(d: &tempfile::TempDir) -> Notifier {
        Notifier::new(d.path().join("n.json"))
    }

    #[test]
    fn emit_stores_redacts_and_bounds() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let long = "x".repeat(5000);
        let note = n
            .emit_at(
                at(0),
                NewNote {
                    source: "test".into(),
                    title: "token AKIAIOSFODNN7EXAMPLE leaked\u{1b}[31m".into(),
                    body: long,
                    url: Some("javascript:alert(1)".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            !note.title.contains("AKIAIOSFODNN7EXAMPLE"),
            "{}",
            note.title
        );
        assert!(!note.title.contains('\u{1b}'));
        assert!(note.body.chars().count() <= MAX_BODY);
        assert!(note.url.is_none(), "non-http urls are dropped");
        assert_eq!(n.list(false).unwrap().len(), 1);
    }

    #[test]
    fn invalid_notes_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        assert!(n
            .emit_at(
                at(0),
                NewNote {
                    source: "".into(),
                    title: "t".into(),
                    ..Default::default()
                }
            )
            .is_err());
        assert!(n
            .emit_at(
                at(0),
                NewNote {
                    source: "s".into(),
                    title: "  ".into(),
                    ..Default::default()
                }
            )
            .is_err());
    }

    #[test]
    fn keyed_notes_replace_in_place_and_dismiss() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let mut a = nn("PR 1: checks running");
        a.key = Some("pr1".into());
        n.emit_at(at(0), a.clone()).unwrap();
        a.title = "PR 1: green".into();
        n.emit_at(at(10), a).unwrap();
        let all = n.list(false).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].title, "PR 1: green");
        // Another source's identical key is untouched.
        let mut b = nn("other");
        b.source = "elsewhere".into();
        b.key = Some("pr1".into());
        n.emit_at(at(11), b).unwrap();
        assert!(n.dismiss_key("test", "pr1").unwrap());
        assert!(!n.dismiss_key("test", "pr1").unwrap());
        assert_eq!(n.list(false).unwrap().len(), 1);
    }

    #[test]
    fn ttl_expires_notes() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let mut a = nn("short lived");
        a.priority = Priority::Passive;
        a.ttl_secs = Some(1);
        // Created long ago: already expired by the wall clock used in list().
        let old = Utc::now() - chrono::Duration::seconds(100);
        n.emit_at(old, a).unwrap();
        n.emit_at(Utc::now(), nn("fresh")).unwrap();
        let l = n.list(false).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].title, "fresh");
    }

    #[test]
    fn ttl_sweeps_only_passive_notes() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let old = Utc::now() - chrono::Duration::seconds(100);
        for (t, p) in [
            ("crit", Priority::Critical),
            ("def", Priority::Default),
            ("pas", Priority::Passive),
        ] {
            let mut a = nn(t);
            a.priority = p;
            a.ttl_secs = Some(1);
            a.key = Some(t.into());
            n.emit_at(old, a).unwrap();
        }
        let titles: Vec<_> = n
            .list(false)
            .unwrap()
            .into_iter()
            .map(|x| x.title)
            .collect();
        assert_eq!(titles, vec!["crit", "def"]);
    }

    #[test]
    fn payload_caps_actions_and_refunded_tokens() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let mut a = nn("with actions");
        a.actions = vec![
            NoteAction {
                id: "open".into(),
                label: "Open".into(),
                url: Some("/chat/3".into()),
            },
            NoteAction {
                id: "ext".into(),
                label: "Ext".into(),
                url: Some("https://evil.example".into()),
            },
            NoteAction {
                id: "none".into(),
                label: "None".into(),
                url: None,
            },
        ];
        let note = n.emit_at(at(0), a).unwrap();
        assert_eq!(note.actions[0].url.as_deref(), Some("/chat/3"));
        assert_eq!(
            note.actions[1].url, None,
            "external urls are not dashboard-internal"
        );
        assert_eq!(note.actions.len(), 3);
        let mut bad = nn("too many");
        bad.actions = (0..6)
            .map(|i| NoteAction {
                id: i.to_string(),
                label: "x".into(),
                url: None,
            })
            .collect();
        assert!(n.emit_at(at(1), bad).is_err());
        let mut long = nn("long key");
        long.key = Some("k".repeat(MAX_SHORT_STRING + 1));
        assert!(n.emit_at(at(1), long).is_err());
        // Refused payloads do not drain the source's bucket: 10 more valid emits still pass.
        for i in 0..9 {
            let mut ok = nn("ok");
            ok.key = Some(format!("k{i}"));
            n.emit_at(at(2), ok).unwrap();
        }
    }

    #[tokio::test]
    async fn dismiss_cli_removes_keyed_note() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let mut a = nn("x");
        a.key = Some("k".into());
        a.source = "cli".into();
        n.emit(a).unwrap();
        let out = run_with(
            &n,
            NotifyCmd::Dismiss {
                source: "cli".into(),
                key: "k".into(),
            },
        )
        .await
        .unwrap();
        assert!(out.starts_with("dismissed"));
        assert!(n.list(false).unwrap().is_empty());
    }

    #[test]
    fn ack_unack_unread_clear() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let a = n.emit_at(at(0), nn("a")).unwrap();
        n.emit_at(at(5), nn("b")).unwrap();
        assert_eq!(n.unread().unwrap(), 2);
        assert_eq!(n.set_acked(Some(&a.ts), true).unwrap(), 1);
        assert_eq!(n.unread().unwrap(), 1);
        assert_eq!(n.set_acked(Some(&a.ts), true).unwrap(), 0, "idempotent");
        assert_eq!(n.set_acked(Some(&a.ts), false).unwrap(), 1);
        assert_eq!(n.set_acked(None, true).unwrap(), 2);
        assert_eq!(n.clear(true).unwrap(), 2);
        assert!(n.list(false).unwrap().is_empty());
    }

    #[test]
    fn rate_limit_is_per_source_with_refill() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        for i in 0..10 {
            n.emit_at(at(0), nn(&format!("n{i}"))).unwrap();
        }
        assert!(n
            .emit_at(at(0), nn("burst over"))
            .unwrap_err()
            .to_string()
            .contains("rate limit"));
        let mut other = nn("other source");
        other.source = "other".into();
        n.emit_at(at(0), other).unwrap();
        // One token refills after the interval.
        n.emit_at(at(7), nn("later")).unwrap();
    }

    #[test]
    fn inbox_is_capped_and_survives_corruption() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        std::fs::write(n.path(), "{ not json").unwrap();
        n.emit_at(at(0), nn("after corruption")).unwrap();
        assert_eq!(n.list(false).unwrap().len(), 1);
        let big: Vec<Note> = (0..MAX_NOTES + 20)
            .map(|i| Note {
                ts: format!("2026-01-01T00:00:{i:05}Z"),
                source: "s".into(),
                title: format!("t{i}"),
                body: String::new(),
                priority: Priority::Passive,
                key: None,
                group: None,
                url: None,
                session: None,
                expires_at: None,
                acked: false,
                actions: vec![],
                icon: None,
                meta: None,
            })
            .collect();
        std::fs::write(n.path(), serde_json::to_string(&big).unwrap()).unwrap();
        n.emit_at(at(0), nn("one more")).unwrap();
        let all = n.list(false).unwrap();
        assert_eq!(all.len(), MAX_NOTES);
        assert_eq!(all.last().unwrap().title, "one more");
    }

    #[test]
    fn toast_policy_by_priority() {
        let d = tempfile::tempdir().unwrap();
        let rec = Arc::new(RecordingToast(Mutex::new(vec![])));
        let n = notifier(&d).with_os(rec.clone());
        for (p, title) in [
            (Priority::Passive, "p"),
            (Priority::Default, "d"),
            (Priority::Critical, "c"),
        ] {
            let mut x = nn(title);
            x.priority = p;
            n.emit_at(at(0), x).unwrap();
        }
        let got = rec.0.lock().unwrap().clone();
        assert_eq!(
            got.iter().map(|g| g.0.as_str()).collect::<Vec<_>>(),
            vec!["d", "c"]
        );
        assert_eq!(
            n.list(false).unwrap().len(),
            3,
            "passive notes still reach the inbox"
        );
    }

    #[test]
    fn a_failing_toast_never_fails_the_emit() {
        struct Boom;
        impl OsToast for Boom {
            fn toast(&self, _: &str, _: &str, _: Priority) -> Result<()> {
                bail!("no display")
            }
        }
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d).with_os(Arc::new(Boom));
        assert!(n.emit_at(at(0), nn("x")).is_ok());
    }

    #[test]
    fn os_command_shapes_are_injection_safe() {
        assert_eq!(applescript_quote("a\"b\\c\nd"), "a\\\"b\\\\c d");
        if let Some((bin, args)) =
            toast_command("T\" & do shell script \"x", "-b\"ody", Priority::Critical)
        {
            if bin == "osascript" {
                assert_eq!(args[0], "-e");
                assert!(
                    args[1].contains("with title \"T\\\" & do shell script \\\"x\""),
                    "{}",
                    args[1]
                );
            } else {
                assert_eq!(bin, "notify-send");
                let dd = args.iter().position(|a| a == "--").unwrap();
                assert_eq!(
                    args[dd + 2],
                    "-b\"ody",
                    "body follows the `--` terminator as data"
                );
                assert!(args.contains(&"critical".to_string()));
            }
        }
    }

    #[test]
    fn previews_flatten_markdown() {
        assert_eq!(
            plain_preview(
                "## Heading\n```rust\nlet x = 1;\n```\n- **bold** `code`\n\nend",
                100
            ),
            "Heading let x = 1; bold code end"
        );
        let p = plain_preview(&"word ".repeat(100), 20);
        assert_eq!(p.chars().count(), 20);
        assert!(p.ends_with("..."));
    }

    #[tokio::test]
    async fn webhook_receives_the_delivered_note_and_failure_is_swallowed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut got = String::new();
            loop {
                let n = s.read(&mut buf).await.unwrap();
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
                if let Some(i) = got.find("\r\n\r\n") {
                    let len: usize = got[..i]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if got.len() >= i + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            let _ = tx.send(got);
        });
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d).with_webhook(format!("http://{addr}/hook"));
        n.emit_all(nn("hello hook")).await.unwrap();
        let req = rx.await.unwrap();
        assert!(req.starts_with("POST /hook"));
        assert!(req.contains("\"title\":\"hello hook\""));
        // A dead webhook does not fail the emit.
        let dead = notifier(&d).with_webhook("http://127.0.0.1:1/x");
        assert!(dead.emit_all(nn("still stored")).await.is_ok());
        assert!(
            post_webhook("file:///etc/passwd", &n.list(false).unwrap()[0])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cli_commands_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let n = notifier(&d);
        let out = run_with(
            &n,
            NotifyCmd::Send {
                title: "T".into(),
                body: "B".into(),
                priority: "critical".into(),
                key: None,
                source: "cli".into(),
                group: None,
                url: None,
                ttl: None,
                session: None,
            },
        )
        .await
        .unwrap();
        assert!(out.starts_with("sent "));
        assert!(run_with(
            &n,
            NotifyCmd::List {
                all: false,
                json: false
            }
        )
        .await
        .unwrap()
        .contains("[critical] T"));
        assert!(run_with(
            &n,
            NotifyCmd::Ack {
                id: None,
                all: false
            }
        )
        .await
        .is_err());
        assert_eq!(
            run_with(
                &n,
                NotifyCmd::Ack {
                    id: None,
                    all: true
                }
            )
            .await
            .unwrap(),
            "acknowledged 1"
        );
        assert_eq!(
            run_with(
                &n,
                NotifyCmd::List {
                    all: false,
                    json: false
                }
            )
            .await
            .unwrap(),
            "no notifications"
        );
        assert!(Priority::parse("loud").is_err());
    }

    #[test]
    fn policy_mutes_floors_and_quiet_hours() {
        let now = Utc::now();
        let mut p = Policy::default();
        assert!(!p.suppresses(Priority::Passive, now));
        p.min = Some(Priority::Default);
        assert!(p.suppresses(Priority::Passive, now));
        assert!(!p.suppresses(Priority::Default, now));
        p = Policy {
            mute_until: Some(now + chrono::Duration::hours(1)),
            ..Default::default()
        };
        assert!(
            p.suppresses(Priority::Critical, now),
            "an explicit mute silences everything"
        );
        assert!(!p.suppresses(Priority::Critical, now + chrono::Duration::hours(2)));
        // A window that covers the whole day: only critical passes.
        p = Policy {
            quiet: parse_quiet_hours("00:00-23:59"),
            ..Default::default()
        };
        let noon = chrono::Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .and_then(|n| chrono::Local.from_local_datetime(&n).earliest())
            .unwrap()
            .with_timezone(&Utc);
        assert!(p.suppresses(Priority::Default, noon));
        assert!(!p.suppresses(Priority::Critical, noon));
        assert!(parse_quiet_hours("garbage").is_none());
        let wrap = parse_quiet_hours("22:00-07:00").unwrap();
        assert!(wrap.0 > wrap.1);
    }

    #[test]
    fn muted_notifier_still_fills_the_inbox_but_skips_toasts() {
        let d = tempfile::tempdir().unwrap();
        let toast = Arc::new(RecordingToast(Mutex::new(vec![])));
        let n = Notifier::new(d.path().join("n.json"))
            .with_os(toast.clone())
            .with_policy(Policy {
                mute_until: Some(Utc::now() + chrono::Duration::hours(1)),
                ..Default::default()
            });
        n.emit(NewNote {
            source: "t".into(),
            title: "hello".into(),
            priority: Priority::Critical,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(n.list(false).unwrap().len(), 1);
        assert!(toast.0.lock().unwrap().is_empty());
    }
}
