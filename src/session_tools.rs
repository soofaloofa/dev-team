//! `session_*` tools (port of KiroCrew `session-control.md`): one session observes and drives the
//! sessions it created. Every mutating verb is fenced to the caller's own creations (a session it
//! created via `session_create`/`session_fork`, or a subagent child); reads of transcripts are
//! redacted before they leave the process.
//!
//! Stop, steer and queue act through the in-process [`crate::lifecycle`] registry, so they reach
//! sessions running in this process. Disable the whole surface with `DEV_TEAM_SESSION_CONTROL=off`.
use crate::engine::Engine;
use crate::lifecycle::{self, SendMode, SendOutcome, StopOutcome};
use crate::store::sessions::SessionMeta;
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::{Block, ToolSpec};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_TITLE: usize = 200;
const MAX_NOTE: usize = 2_000;
const MAX_ROW_CHARS: usize = 2_000;
const DEFAULT_READ: usize = 10;
const MAX_READ: usize = 50;
/// Sessions one caller may create per window.
const CREATE_LIMIT: usize = 20;
const CREATE_WINDOW: Duration = Duration::from_secs(300);

pub fn enabled() -> bool {
    !matches!(
        std::env::var("DEV_TEAM_SESSION_CONTROL")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "0" | "false" | "no"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Create,
    Fork,
    Stop,
    Send,
    Broadcast,
    Status,
    Read,
    Close,
    Revive,
    HistoryList,
    Rename,
    SetNote,
    Queue,
    Retry,
    Continue,
}

const VERBS: &[Verb] = &[
    Verb::Create,
    Verb::Fork,
    Verb::Stop,
    Verb::Send,
    Verb::Broadcast,
    Verb::Status,
    Verb::Read,
    Verb::Close,
    Verb::Revive,
    Verb::HistoryList,
    Verb::Rename,
    Verb::SetNote,
    Verb::Queue,
    Verb::Retry,
    Verb::Continue,
];

impl Verb {
    fn name(self) -> &'static str {
        match self {
            Verb::Create => "session_create",
            Verb::Fork => "session_fork",
            Verb::Stop => "session_stop",
            Verb::Send => "session_send",
            Verb::Broadcast => "session_broadcast",
            Verb::Status => "session_status",
            Verb::Read => "session_read_message",
            Verb::Close => "session_close",
            Verb::Revive => "session_revive",
            Verb::HistoryList => "session_history_list",
            Verb::Rename => "session_rename",
            Verb::SetNote => "session_set_note",
            Verb::Queue => "session_queue",
            Verb::Retry => "session_retry",
            Verb::Continue => "session_continue",
        }
    }
    fn read_only(self) -> bool {
        matches!(self, Verb::Status | Verb::Read | Verb::HistoryList)
    }
    fn requires_approval(self) -> bool {
        matches!(
            self,
            Verb::Create
                | Verb::Fork
                | Verb::Stop
                | Verb::Send
                | Verb::Broadcast
                | Verb::Close
                | Verb::Revive
                | Verb::Retry
                | Verb::Continue
        )
    }
    fn describe(self) -> (&'static str, Value, Vec<&'static str>) {
        let t = json!({"type":"string","description":"session id or unique id prefix"});
        let mode = json!({"type":"string","enum":["queue","steer"],
            "description":"queue: run as the next turn; steer: cut into the running turn"});
        match self {
            Verb::Create => (
                "Open a new session you will own. Empty unless `message` seeds its first turn (runs in the background).",
                json!({"title":{"type":"string"},"agent":{"type":"string"},"cwd":{"type":"string"},"message":{"type":"string"}}),
                vec![],
            ),
            Verb::Fork => (
                "Open a new session that carries a copy of a transcript (yours by default), optionally cut after `upto` messages.",
                json!({"source":t,"title":{"type":"string"},"upto":{"type":"integer","minimum":1}}),
                vec![],
            ),
            Verb::Stop => (
                "Stop a session's in-flight turn. Safe to re-send: a repeat inside two minutes never escalates to the hard stop (which drops its queue and kills its shells).",
                json!({"target":t}),
                vec!["target"],
            ),
            Verb::Send => (
                "Deliver a message another session runs as its next turn (`queue`), or cut into the turn already running (`steer`). An idle session starts a turn.",
                json!({"target":t,"message":{"type":"string"},"mode":mode}),
                vec!["target", "message", "mode"],
            ),
            Verb::Broadcast => (
                "Deliver ONE message to several sessions: name `targets`, or set `all` to reach every open session you created. Exactly one of the two. Reports per target.",
                json!({"targets":{"type":"array","items":{"type":"string"}},"all":{"type":"boolean"},"message":{"type":"string"},"mode":mode}),
                vec!["message", "mode"],
            ),
            Verb::Status => (
                "List the sessions you created and what each is doing.",
                json!({}),
                vec![],
            ),
            Verb::Read => (
                "Read a session's transcript tail plus liveness. Poll with `since=<previous next_since>` to read only what arrived; a stale cursor is refused, not clamped.",
                json!({"target":t,"since":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":MAX_READ}}),
                vec!["target"],
            ),
            Verb::Close => (
                "Archive a session (recoverable, heavier than stop: its running turn is cancelled). `target` omitted closes yourself.",
                json!({"target":t}),
                vec![],
            ),
            Verb::Revive => (
                "Bring an archived session you created back into the live roster.",
                json!({"target":t}),
                vec!["target"],
            ),
            Verb::HistoryList => (
                "List archived sessions you created that can be revived, newest first.",
                json!({}),
                vec![],
            ),
            Verb::Rename => (
                "Set a session's title (yours when `target` is omitted).",
                json!({"target":t,"title":{"type":"string"}}),
                vec!["title"],
            ),
            Verb::SetNote => (
                "Leave a note a session you created sees at the start of its next turn.",
                json!({"target":t,"note":{"type":"string"}}),
                vec!["target", "note"],
            ),
            Verb::Queue => (
                "List a session's queued messages, or `move` one you queued (never ahead of someone else's).",
                json!({"target":t,"action":{"type":"string","enum":["list","move"]},"from":{"type":"integer","minimum":0},"to":{"type":"integer","minimum":0}}),
                vec!["target"],
            ),
            Verb::Retry => (
                "Re-run a session whose last turn failed or was cancelled (refused when it did not).",
                json!({"target":t}),
                vec!["target"],
            ),
            Verb::Continue => (
                "Ask an idle session to continue, as the Continue button does.",
                json!({"target":t}),
                vec!["target"],
            ),
        }
    }
}

struct Ctx {
    engine: Engine,
    caller: String,
    cwd: PathBuf,
}

struct SessionTool {
    ctx: Arc<Ctx>,
    verb: Verb,
}

/// The session-control tools for `caller`. Empty when disabled.
pub fn tools(engine: &Engine, caller: &str, cwd: &std::path::Path) -> Vec<Arc<dyn ExtraTool>> {
    if !enabled() {
        return vec![];
    }
    let ctx = Arc::new(Ctx {
        engine: engine.clone(),
        caller: caller.to_string(),
        cwd: cwd.to_path_buf(),
    });
    VERBS
        .iter()
        .map(|v| {
            Arc::new(SessionTool {
                ctx: ctx.clone(),
                verb: *v,
            }) as Arc<dyn ExtraTool>
        })
        .collect()
}

#[async_trait]
impl ExtraTool for SessionTool {
    fn spec(&self) -> ToolSpec {
        let (desc, props, required) = self.verb.describe();
        ToolSpec {
            name: self.verb.name().into(),
            description: desc.into(),
            input_schema: json!({"type":"object","properties":props,"required":required}),
        }
    }
    fn read_only(&self) -> bool {
        self.verb.read_only()
    }
    fn requires_approval(&self) -> bool {
        self.verb.requires_approval()
    }
    async fn call(&self, input: Value) -> ToolOutput {
        match self.ctx.run(self.verb, &input).await {
            Ok(s) => ToolOutput::ok(s),
            Err(e) => ToolOutput::err(e),
        }
    }
}

// ------------------------------------------------------------------ helpers

fn create_log() -> &'static Mutex<std::collections::HashMap<String, Vec<Instant>>> {
    static L: OnceLock<Mutex<std::collections::HashMap<String, Vec<Instant>>>> = OnceLock::new();
    L.get_or_init(Default::default)
}

/// Admit one creation for `caller` or say when to retry.
fn admit_create(caller: &str, now: Instant) -> Result<(), String> {
    let mut g = create_log().lock().unwrap();
    let v = g.entry(caller.to_string()).or_default();
    v.retain(|t| now.saturating_duration_since(*t) < CREATE_WINDOW);
    if v.len() >= CREATE_LIMIT {
        return Err(format!(
            "rate_limited: at most {CREATE_LIMIT} sessions per {}s",
            CREATE_WINDOW.as_secs()
        ));
    }
    v.push(now);
    Ok(())
}

/// A title is refused when empty, invisible, or over the limit; control characters are stripped.
pub fn clean_title(raw: &str) -> Result<String, String> {
    let t: String = raw.chars().filter(|c| !c.is_control()).collect();
    let t = t.trim().to_string();
    if t.is_empty() {
        return Err("invalid_title: empty".into());
    }
    if t.chars().count() > MAX_TITLE {
        return Err(format!("invalid_title: over {MAX_TITLE} characters"));
    }
    Ok(crate::redact::redact(&t))
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n).collect();
        t.push_str("...[truncated]");
        t
    }
}

fn render_message(m: &crate::types::Message) -> String {
    let mut parts = vec![];
    for b in &m.content {
        parts.push(match b {
            Block::Text { text } => text.clone(),
            Block::ToolUse { name, input, .. } => format!("[tool_use {name} {input}]"),
            Block::ToolResult {
                content, is_error, ..
            } => format!(
                "[tool_result{}: {}]",
                if *is_error { " error" } else { "" },
                cut(content, 300)
            ),
        });
    }
    crate::redact::redact(&cut(&parts.join("\n"), MAX_ROW_CHARS))
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn json_out(v: Value) -> Result<String, String> {
    Ok(serde_json::to_string_pretty(&v).unwrap_or_default())
}

impl Ctx {
    fn store(&self) -> &crate::store::sessions::SessionStore {
        self.engine.sessions()
    }

    fn resolve(&self, v: &Value, key: &str, default_self: bool) -> Result<SessionMeta, String> {
        let id = match str_of(v, key) {
            Some(p) => self
                .store()
                .resolve(p)
                .map_err(|e| format!("target_not_found: {e}"))?,
            None if default_self => self.caller.clone(),
            None => return Err(format!("missing required field `{key}`")),
        };
        self.store()
            .meta(&id)
            .map_err(|_| "target_not_found".to_string())
    }

    fn owns(&self, m: &SessionMeta) -> bool {
        m.created_by.as_deref() == Some(self.caller.as_str())
            || m.parent.as_deref() == Some(self.caller.as_str())
    }

    /// The creator fence: self is refused unless `allow_self`; anything else must have been
    /// created by (or be a subagent child of) the caller.
    fn authorize(&self, m: &SessionMeta, allow_self: bool) -> Result<(), String> {
        if m.id == self.caller {
            return if allow_self {
                Ok(())
            } else {
                Err("self_target: this verb does not act on your own session".into())
            };
        }
        if self.owns(m) {
            Ok(())
        } else {
            Err("not_creator: you may only act on sessions you created".into())
        }
    }

    fn deliver(&self, m: &SessionMeta, text: &str, mode: SendMode) -> Result<String, String> {
        if m.closed {
            return Err("target_closed: revive it first".into());
        }
        if m.id == self.caller {
            // A session may park a follow-up for itself, never cut into its own turn.
            if mode == SendMode::Steer {
                return Err("self_target: cannot steer your own turn".into());
            }
            let n = lifecycle::global().enqueue(&m.id, text, Some(&self.caller))?;
            return Ok(format!("queued behind your current turn at position {n}"));
        }
        let text = crate::redact::redact(text);
        match lifecycle::global().send(&m.id, &text, mode, Some(&self.caller))? {
            SendOutcome::Steered => Ok("steered into the running turn".into()),
            SendOutcome::Queued(n) => Ok(format!("queued at position {n}")),
            SendOutcome::Idle => {
                dispatch_background(&self.engine, &m.id, &text);
                Ok("target was idle: started a turn".into())
            }
        }
    }

    async fn run(&self, verb: Verb, v: &Value) -> Result<String, String> {
        match verb {
            Verb::Create => {
                admit_create(&self.caller, Instant::now())?;
                let title = match str_of(v, "title") {
                    Some(t) => Some(clean_title(t)?),
                    None => None,
                };
                let cwd = str_of(v, "cwd")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.cwd.clone());
                if !cwd.is_dir() {
                    return Err(format!("invalid cwd: {}", cwd.display()));
                }
                let m = self
                    .engine
                    .new_session(str_of(v, "agent"), &cwd)
                    .map_err(|e| format!("{e:#}"))?;
                let caller = self.caller.clone();
                self.store()
                    .update_meta(&m.id, |x| {
                        x.created_by = Some(caller);
                        if let Some(t) = title {
                            x.title = t;
                        }
                    })
                    .map_err(|e| format!("{e:#}"))?;
                let mut started = false;
                if let Some(msg) = str_of(v, "message") {
                    dispatch_background(&self.engine, &m.id, &crate::redact::redact(msg));
                    started = true;
                }
                json_out(json!({"ok":true,"session":m.id,"agent":m.agent,"started":started}))
            }
            Verb::Fork => {
                let src = self.resolve(v, "source", true)?;
                if src.id != self.caller {
                    self.authorize(&src, false)?;
                }
                let mut h = self.store().load(&src.id).map_err(|e| format!("{e:#}"))?;
                if let Some(n) = v.get("upto").and_then(Value::as_u64) {
                    h.truncate(n as usize);
                }
                lifecycle::normalize_history(&mut h);
                let title = match str_of(v, "title") {
                    Some(t) => clean_title(t)?,
                    None => cut(&format!("fork of {}", src.title), MAX_TITLE),
                };
                admit_create(&self.caller, Instant::now())?;
                let child = self
                    .store()
                    .create(&src.agent, &src.backend, &src.cwd)
                    .map_err(|e| format!("{e:#}"))?;
                self.store()
                    .replace(&child.id, &h)
                    .map_err(|e| format!("{e:#}"))?;
                let caller = self.caller.clone();
                self.store()
                    .update_meta(&child.id, |x| {
                        x.created_by = Some(caller);
                        x.title = title;
                    })
                    .map_err(|e| format!("{e:#}"))?;
                json_out(
                    json!({"ok":true,"session":child.id,"messages":h.len(),"forked_from":src.id}),
                )
            }
            Verb::Stop => {
                let m = self.resolve(v, "target", false)?;
                self.authorize(&m, false)?;
                let out = lifecycle::global().stop(&m.id, &self.caller);
                let (state, info) = match out {
                    StopOutcome::NotRunning => (
                        "not_running",
                        "nothing to stop (not running in this process)".to_string(),
                    ),
                    StopOutcome::Cancelled => ("cancelled", "stop requested".to_string()),
                    StopOutcome::AlreadyStopping => (
                        "already_stopping",
                        "its cancel is still in flight; treated as a retry, nothing escalated"
                            .to_string(),
                    ),
                    StopOutcome::Escalated { dropped, killed } => (
                        "escalated",
                        format!("hard stop: dropped {dropped} queued/steered message(s), killed {killed} process group(s)"),
                    ),
                };
                json_out(json!({"ok":true,"state":state,"info":info}))
            }
            Verb::Send => {
                let m = self.resolve(v, "target", false)?;
                let msg = str_of(v, "message").ok_or("missing required field `message`")?;
                let mode = str_of(v, "mode")
                    .and_then(SendMode::parse)
                    .ok_or("`mode` must be `queue` or `steer`")?;
                if m.id != self.caller {
                    self.authorize(&m, false)?;
                }
                let r = self.deliver(&m, msg, mode)?;
                json_out(json!({"ok":true,"target":m.id,"result":r}))
            }
            Verb::Broadcast => {
                let msg = str_of(v, "message").ok_or("missing required field `message`")?;
                let mode = str_of(v, "mode")
                    .and_then(SendMode::parse)
                    .ok_or("`mode` must be `queue` or `steer`")?;
                let names: Vec<&str> = v
                    .get("targets")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let all = v.get("all").and_then(Value::as_bool).unwrap_or(false);
                if all == !names.is_empty() {
                    return Err("select exactly one of `targets` or `all: true`".into());
                }
                let metas: Vec<Result<SessionMeta, String>> = if all {
                    self.store()
                        .list()
                        .map_err(|e| format!("{e:#}"))?
                        .into_iter()
                        .filter(|m| m.id != self.caller && !m.closed && self.owns(m))
                        .map(Ok)
                        .collect()
                } else {
                    names
                        .iter()
                        .map(|n| {
                            self.resolve(&json!({"t": n}), "t", false)
                                .and_then(|m| self.authorize(&m, false).map(|_| m))
                        })
                        .collect()
                };
                let rows: Vec<Value> = metas
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| match r.and_then(|m| {
                        self.deliver(&m, msg, mode).map(|s| (m.id, s))
                    }) {
                        Ok((id, s)) => json!({"target":id,"ok":true,"result":s}),
                        Err(e) => json!({"target":names.get(i).copied().unwrap_or("*"),"ok":false,"error":e}),
                    })
                    .collect();
                json_out(json!({"ok":true,"results":rows}))
            }
            Verb::Status => {
                let reg = lifecycle::global();
                let rows: Vec<Value> = self
                    .store()
                    .list()
                    .map_err(|e| format!("{e:#}"))?
                    .into_iter()
                    .filter(|m| self.owns(m))
                    .map(|m| {
                        let s = reg.status(&m.id);
                        let activity = if s.stopping {
                            "stopping"
                        } else if s.running {
                            "turn"
                        } else if s.breaker_open_secs.is_some() {
                            "breaker_open"
                        } else {
                            "idle"
                        };
                        json!({"session":m.id,"title":m.title,"agent":m.agent,"closed":m.closed,
                            "running":s.running,"activity":activity,"queue_depth":s.queue_depth,
                            "elapsed_secs":s.elapsed_secs,"last_error":s.last_error,
                            "updated":m.updated.to_rfc3339()})
                    })
                    .collect();
                json_out(json!({"sessions":rows}))
            }
            Verb::Read => {
                let m = self.resolve(v, "target", false)?;
                let h = self.store().load(&m.id).map_err(|e| format!("{e:#}"))?;
                let total = h.len();
                let limit = v
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, MAX_READ))
                    .unwrap_or(DEFAULT_READ);
                let start = match v.get("since").and_then(Value::as_u64) {
                    Some(s) => {
                        let s = s as usize;
                        if s > total {
                            return Err(format!("cursor_unavailable: since={s} is past the end ({total}); the transcript was compacted or rewound; read a tail instead"));
                        }
                        s
                    }
                    None => total.saturating_sub(limit),
                };
                // A since-read keeps the oldest rows and resumes at the first one left out.
                let end = (start + limit).min(total);
                let st = lifecycle::global().status(&m.id);
                let rows: Vec<Value> = h[start..end]
                    .iter()
                    .enumerate()
                    .map(|(i, msg)| json!({"index":start + i,"role":msg.role,"text":render_message(msg)}))
                    .collect();
                json_out(json!({"session":m.id,"title":m.title,"running":st.running,
                    "stopping":st.stopping,"queue_depth":st.queue_depth,
                    "total":total,"next_since":end,"messages":rows}))
            }
            Verb::Close => {
                let m = self.resolve(v, "target", true)?;
                self.authorize(&m, true)?;
                let stopped =
                    lifecycle::global().stop(&m.id, &self.caller) == StopOutcome::Cancelled;
                lifecycle::global().queue_clear(&m.id);
                self.store()
                    .set_closed(&m.id, true)
                    .map_err(|e| format!("{e:#}"))?;
                json_out(json!({"ok":true,"closed":m.id,"cancelled_turn":stopped}))
            }
            Verb::Revive => {
                let m = self.resolve(v, "target", false)?;
                self.authorize(&m, false)?;
                if !m.closed {
                    return Err("not_closed: the session is already open".into());
                }
                self.store()
                    .set_closed(&m.id, false)
                    .map_err(|e| format!("{e:#}"))?;
                json_out(json!({"ok":true,"revived":m.id}))
            }
            Verb::HistoryList => {
                let rows: Vec<Value> = self
                    .store()
                    .list()
                    .map_err(|e| format!("{e:#}"))?
                    .into_iter()
                    .filter(|m| m.closed && self.owns(m))
                    .map(|m| json!({"session":m.id,"title":m.title,"agent":m.agent,"updated":m.updated.to_rfc3339()}))
                    .collect();
                json_out(json!({"archived":rows}))
            }
            Verb::Rename => {
                let m = self.resolve(v, "target", true)?;
                self.authorize(&m, true)?;
                let t = clean_title(str_of(v, "title").ok_or("missing required field `title`")?)?;
                let t2 = t.clone();
                self.store()
                    .update_meta(&m.id, |x| x.title = t2)
                    .map_err(|e| format!("{e:#}"))?;
                json_out(json!({"ok":true,"session":m.id,"title":t}))
            }
            Verb::SetNote => {
                let m = self.resolve(v, "target", false)?;
                self.authorize(&m, false)?;
                let note = str_of(v, "note").ok_or("missing required field `note`")?;
                if note.chars().count() > MAX_NOTE {
                    return Err(format!("note over {MAX_NOTE} characters"));
                }
                let n = crate::redact::redact(note);
                let from = self.caller.clone();
                self.store()
                    .update_meta(&m.id, |x| {
                        x.note = Some(format!("from session {from}: {n}"))
                    })
                    .map_err(|e| format!("{e:#}"))?;
                json_out(json!({"ok":true,"session":m.id}))
            }
            Verb::Queue => {
                let m = self.resolve(v, "target", false)?;
                self.authorize(&m, true)?;
                match str_of(v, "action").unwrap_or("list") {
                    "list" => {}
                    "move" => {
                        let f = v
                            .get("from")
                            .and_then(Value::as_u64)
                            .ok_or("missing `from`")?;
                        let t = v.get("to").and_then(Value::as_u64).ok_or("missing `to`")?;
                        lifecycle::global().queue_move(
                            &m.id,
                            f as usize,
                            t as usize,
                            &self.caller,
                        )?;
                    }
                    other => return Err(format!("unknown action `{other}`")),
                }
                let rows: Vec<Value> = lifecycle::global()
                    .queue_list(&m.id)
                    .into_iter()
                    .enumerate()
                    .map(|(i, q)| {
                        json!({"index":i,"text":cut(&crate::redact::redact(&q.text), 300),
                            "sender":q.sender,"mine":q.sender.as_deref() == Some(self.caller.as_str())})
                    })
                    .collect();
                json_out(json!({"session":m.id,"queue":rows}))
            }
            Verb::Retry | Verb::Continue => {
                let m = self.resolve(v, "target", false)?;
                self.authorize(&m, false)?;
                if m.closed {
                    return Err("target_closed: revive it first".into());
                }
                if lifecycle::global().status(&m.id).running {
                    return Err("target_busy: a turn is running".into());
                }
                let h = self.store().load(&m.id).map_err(|e| format!("{e:#}"))?;
                if verb == Verb::Retry && !lifecycle::last_turn_interrupted(&h) {
                    return Err(
                        "turn_not_failed: the last turn did not fail or get cancelled".into(),
                    );
                }
                let text = if verb == Verb::Retry {
                    "Your previous turn was interrupted. Please carry on and finish the request."
                } else {
                    "Continue."
                };
                dispatch_background(&self.engine, &m.id, text);
                json_out(json!({"ok":true,"session":m.id,"started":true}))
            }
        }
    }
}

/// Run `text` as a turn of session `id` on a background task (output dropped; the transcript
/// keeps it). Turns serialize on the session's mutex, so racing dispatches queue up in order.
pub fn dispatch_background(engine: &Engine, id: &str, text: &str) {
    let engine = engine.clone();
    let (id, text) = (id.to_string(), text.to_string());
    tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        if let Err(e) = engine.run_turn(&id, &text, tx).await {
            tracing::warn!("background turn for session {id} failed: {e:#}");
        }
        drain.abort();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::config::Config;
    use crate::engine::BackendFactory;
    use crate::store::lessons::LessonStore;
    use crate::store::memory::MemoryStore;
    use crate::store::sessions::SessionStore;
    use crate::tools::builtin::AutoDeny;
    use crate::tools::ToolHost;
    use crate::types::{EventTx, Message, TurnRequest, TurnResult};

    /// Replies "echo: <last>"; a message starting "slow" waits until cancelled.
    struct Mock;
    #[async_trait]
    impl Backend for Mock {
        fn name(&self) -> &'static str {
            "mock"
        }
        async fn run_turn(
            &self,
            req: TurnRequest,
            _t: Arc<dyn ToolHost>,
            _e: EventTx,
        ) -> anyhow::Result<TurnResult> {
            let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
            if last.starts_with("slow") {
                req.ctl.cancel.cancelled().await;
                return Err(crate::ctl::KindError::new(
                    crate::ctl::ErrKind::Cancelled,
                    "turn cancelled",
                )
                .into());
            }
            let t = format!("echo: {last}");
            Ok(TurnResult {
                text: t.clone(),
                new_messages: vec![Message::assistant_text(t)],
                ..Default::default()
            })
        }
    }

    fn engine(d: &std::path::Path) -> Engine {
        let cfg = Config {
            approval_mode: "auto".into(),
            backend: "mock".into(),
            ..Config::default()
        };
        let factory: BackendFactory = Arc::new(|_, _| Ok(Arc::new(Mock) as Arc<dyn Backend>));
        Engine::with_parts(
            cfg,
            SessionStore::new(d.join("s")),
            MemoryStore::new(d.join("m")),
            LessonStore::new(d.join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![d.join("agents")], vec![d.join("skills")])
    }

    fn ctx(e: &Engine, caller: &str, cwd: &std::path::Path) -> Ctx {
        Ctx {
            engine: e.clone(),
            caller: caller.into(),
            cwd: cwd.to_path_buf(),
        }
    }

    async fn call(c: &Ctx, v: Verb, input: Value) -> Result<Value, String> {
        c.run(v, &input)
            .await
            .map(|s| serde_json::from_str(&s).unwrap())
    }

    #[tokio::test]
    async fn create_fence_and_status() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let parent = e.new_session(None, d.path()).unwrap();
        let c = ctx(&e, &parent.id, d.path());
        let r = call(&c, Verb::Create, json!({"title":"worker\u{7}1"}))
            .await
            .unwrap();
        let kid = r["session"].as_str().unwrap().to_string();
        let meta = e.sessions().meta(&kid).unwrap();
        assert_eq!(meta.created_by.as_deref(), Some(parent.id.as_str()));
        assert_eq!(meta.title, "worker1");
        // Status shows it; a stranger sees nothing and cannot touch it.
        let st = call(&c, Verb::Status, json!({})).await.unwrap();
        assert_eq!(st["sessions"].as_array().unwrap().len(), 1);
        let stranger = e.new_session(None, d.path()).unwrap();
        let sc = ctx(&e, &stranger.id, d.path());
        assert!(
            call(&sc, Verb::Status, json!({})).await.unwrap()["sessions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        for (v, inp) in [
            (Verb::Stop, json!({"target":kid})),
            (Verb::Close, json!({"target":kid})),
            (Verb::SetNote, json!({"target":kid,"note":"x"})),
            (
                Verb::Send,
                json!({"target":kid,"message":"hi","mode":"queue"}),
            ),
        ] {
            let err = call(&sc, v, inp).await.unwrap_err();
            assert!(err.starts_with("not_creator"), "{v:?}: {err}");
        }
        // Self-target refused for stop; bad titles refused.
        assert!(call(&c, Verb::Stop, json!({"target":parent.id}))
            .await
            .unwrap_err()
            .starts_with("self_target"));
        assert!(call(&c, Verb::Rename, json!({"title":"\u{7}"}))
            .await
            .unwrap_err()
            .starts_with("invalid_title"));
        assert!(call(&c, Verb::Create, json!({"title":"x".repeat(300)}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn send_to_idle_runs_turn_and_read_cursor() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let parent = e.new_session(None, d.path()).unwrap();
        let c = ctx(&e, &parent.id, d.path());
        let kid = call(&c, Verb::Create, json!({"message":"first"}))
            .await
            .unwrap()["session"]
            .as_str()
            .unwrap()
            .to_string();
        // Wait for the background turn to land.
        for _ in 0..100 {
            if e.sessions().load(&kid).map(|h| h.len()).unwrap_or(0) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let r = call(&c, Verb::Read, json!({"target":kid})).await.unwrap();
        assert_eq!(r["total"], 2);
        assert_eq!(r["next_since"], 2);
        assert!(r["messages"][1]["text"]
            .as_str()
            .unwrap()
            .contains("echo: first"));
        assert_eq!(r["running"], false);
        // Cursor: nothing new at the end; stale cursor refused; since resumes.
        let r2 = call(&c, Verb::Read, json!({"target":kid,"since":2}))
            .await
            .unwrap();
        assert!(r2["messages"].as_array().unwrap().is_empty());
        let err = call(&c, Verb::Read, json!({"target":kid,"since":9}))
            .await
            .unwrap_err();
        assert!(err.starts_with("cursor_unavailable"));
        let r3 = call(&c, Verb::Read, json!({"target":kid,"since":1,"limit":5}))
            .await
            .unwrap();
        assert_eq!(r3["messages"].as_array().unwrap().len(), 1);
        // Send to the now-idle session starts another turn.
        let s = call(
            &c,
            Verb::Send,
            json!({"target":kid,"message":"second","mode":"queue"}),
        )
        .await
        .unwrap();
        assert!(s["result"].as_str().unwrap().contains("started"));
        for _ in 0..100 {
            if e.sessions().load(&kid).map(|h| h.len()).unwrap_or(0) >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(e.sessions().load(&kid).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn stop_running_turn_repairs_transcript_and_queue_drains() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let parent = e.new_session(None, d.path()).unwrap();
        let c = ctx(&e, &parent.id, d.path());
        let kid = call(&c, Verb::Create, json!({"message":"slow work"}))
            .await
            .unwrap()["session"]
            .as_str()
            .unwrap()
            .to_string();
        for _ in 0..100 {
            if lifecycle::global().is_live(&kid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(lifecycle::global().is_live(&kid));
        let st = call(&c, Verb::Status, json!({})).await.unwrap();
        assert_eq!(st["sessions"][0]["activity"], "turn");
        // Queue one message behind it, then stop. The queued one must not run while stopping...
        let q = call(
            &c,
            Verb::Send,
            json!({"target":kid,"message":"later","mode":"queue"}),
        )
        .await
        .unwrap();
        assert!(q["result"].as_str().unwrap().contains("queued"));
        let q = call(&c, Verb::Queue, json!({"target":kid})).await.unwrap();
        assert_eq!(q["queue"].as_array().unwrap().len(), 1);
        let s = call(&c, Verb::Stop, json!({"target":kid})).await.unwrap();
        assert_eq!(s["state"], "cancelled");
        for _ in 0..100 {
            if !lifecycle::global().is_live(&kid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let h = e.sessions().load(&kid).unwrap();
        // user, interruption note; the queued message stayed queued (cancel stops the drain).
        assert_eq!(h.len(), 2);
        assert!(lifecycle::last_turn_interrupted(&h));
        assert_eq!(lifecycle::global().queue_list(&kid).len(), 1);
        // Retry is allowed (last turn interrupted); continue works on a fresh idle session.
        let r = call(&c, Verb::Retry, json!({"target":kid})).await.unwrap();
        assert_eq!(r["started"], true);
        for _ in 0..100 {
            // retry turn + drained queued message ("later") => 2 more exchanges
            if e.sessions().load(&kid).map(|h| h.len()).unwrap_or(0) >= 6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let h = e.sessions().load(&kid).unwrap();
        assert_eq!(h.len(), 6, "{h:?}");
        for w in h.windows(2) {
            assert_ne!(w[0].role, w[1].role);
        }
        assert!(call(&c, Verb::Retry, json!({"target":kid}))
            .await
            .unwrap_err()
            .starts_with("turn_not_failed"));
    }

    #[tokio::test]
    async fn close_revive_fork_note_rename_broadcast() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let parent = e.new_session(None, d.path()).unwrap();
        e.sessions()
            .append(
                &parent.id,
                &[
                    Message::user_text("p1"),
                    Message::assistant_text("a1"),
                    Message::user_text("p2"),
                ],
            )
            .unwrap();
        let c = ctx(&e, &parent.id, d.path());
        let f = call(&c, Verb::Fork, json!({"upto":2,"title":"forked"}))
            .await
            .unwrap();
        let fid = f["session"].as_str().unwrap().to_string();
        assert_eq!(f["messages"], 2);
        let fm = e.sessions().meta(&fid).unwrap();
        assert_eq!(fm.title, "forked");
        assert_eq!(fm.created_by.as_deref(), Some(parent.id.as_str()));

        call(&c, Verb::SetNote, json!({"target":fid,"note":"be brief"}))
            .await
            .unwrap();
        assert!(e
            .sessions()
            .meta(&fid)
            .unwrap()
            .note
            .unwrap()
            .contains("be brief"));
        call(&c, Verb::Rename, json!({"target":fid,"title":"renamed"}))
            .await
            .unwrap();
        assert_eq!(e.sessions().meta(&fid).unwrap().title, "renamed");

        // Broadcast needs exactly one selector.
        assert!(
            call(&c, Verb::Broadcast, json!({"message":"m","mode":"queue"}))
                .await
                .is_err()
        );
        assert!(call(
            &c,
            Verb::Broadcast,
            json!({"message":"m","mode":"queue","all":true,"targets":[fid]})
        )
        .await
        .is_err());
        let b = call(
            &c,
            Verb::Broadcast,
            json!({"message":"hello all","mode":"queue","all":true}),
        )
        .await
        .unwrap();
        assert_eq!(b["results"].as_array().unwrap().len(), 1);
        assert_eq!(b["results"][0]["ok"], true);

        let cl = call(&c, Verb::Close, json!({"target":fid})).await.unwrap();
        assert_eq!(cl["closed"], fid);
        let hist = call(&c, Verb::HistoryList, json!({})).await.unwrap();
        assert_eq!(hist["archived"].as_array().unwrap().len(), 1);
        assert!(call(
            &c,
            Verb::Send,
            json!({"target":fid,"message":"x","mode":"queue"})
        )
        .await
        .unwrap_err()
        .starts_with("target_closed"));
        call(&c, Verb::Revive, json!({"target":fid})).await.unwrap();
        assert!(call(&c, Verb::Revive, json!({"target":fid}))
            .await
            .unwrap_err()
            .starts_with("not_closed"));
        // Self-close is allowed.
        let own = call(&c, Verb::Close, json!({})).await.unwrap();
        assert_eq!(own["closed"], parent.id);
    }

    /// Overflows until the request is smaller: shrink rung first, then compaction.
    struct OverflowMock {
        calls: Mutex<Vec<Vec<Message>>>,
        max_msgs: usize,
        max_result_chars: usize,
    }
    #[async_trait]
    impl Backend for OverflowMock {
        fn name(&self) -> &'static str {
            "mock"
        }
        async fn run_turn(
            &self,
            req: TurnRequest,
            _t: Arc<dyn ToolHost>,
            _e: EventTx,
        ) -> anyhow::Result<TurnResult> {
            let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
            if last.contains("<transcript>") {
                return Ok(TurnResult {
                    text: "SUMMARY".into(),
                    ..Default::default()
                });
            }
            self.calls.lock().unwrap().push(req.messages.clone());
            let biggest = req
                .messages
                .iter()
                .flat_map(|m| m.content.iter())
                .map(|b| match b {
                    Block::ToolResult { content, .. } => content.chars().count(),
                    _ => 0,
                })
                .max()
                .unwrap_or(0);
            if req.messages.len() > self.max_msgs || biggest > self.max_result_chars {
                return Err(crate::ctl::KindError::new(
                    crate::ctl::ErrKind::ContextOverflow,
                    "Input is too long for requested model",
                )
                .into());
            }
            Ok(TurnResult {
                text: "ok".into(),
                new_messages: vec![Message::assistant_text("ok")],
                ..Default::default()
            })
        }
    }

    fn overflow_engine(d: &std::path::Path, b: Arc<OverflowMock>) -> Engine {
        let cfg = Config {
            approval_mode: "auto".into(),
            backend: "mock".into(),
            ..Config::default()
        };
        let factory: BackendFactory = Arc::new(move |_, _| Ok(b.clone() as Arc<dyn Backend>));
        Engine::with_parts(
            cfg,
            SessionStore::new(d.join("s")),
            MemoryStore::new(d.join("m")),
            LessonStore::new(d.join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![d.join("agents")], vec![d.join("skills")])
    }

    #[tokio::test]
    async fn overflow_recovers_by_shrinking_tool_results() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(OverflowMock {
            calls: Default::default(),
            max_msgs: 1000,
            max_result_chars: 5_000,
        });
        let e = overflow_engine(d.path(), b.clone());
        let s = e.new_session(None, d.path()).unwrap();
        e.sessions()
            .append(
                &s.id,
                &[
                    Message::user_text("run it"),
                    Message {
                        role: crate::types::Role::Assistant,
                        content: vec![Block::ToolUse {
                            id: "t1".into(),
                            name: "bash".into(),
                            input: json!({}),
                        }],
                    },
                    Message {
                        role: crate::types::Role::User,
                        content: vec![Block::ToolResult {
                            tool_use_id: "t1".into(),
                            content: "x".repeat(50_000),
                            is_error: false,
                        }],
                    },
                    Message::assistant_text("done"),
                ],
            )
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let r = e.run_turn(&s.id, "next", tx).await.unwrap();
        assert_eq!(r.text, "ok");
        assert_eq!(b.calls.lock().unwrap().len(), 2);
        let mut notices = vec![];
        while let Ok(ev) = rx.try_recv() {
            if let crate::types::Event::Notice(n) = ev {
                notices.push(n);
            }
        }
        assert!(
            notices
                .iter()
                .any(|n| n.contains("shortened 1 tool result")),
            "{notices:?}"
        );
        // The shrink was persisted so the next turn does not overflow again.
        let h = e.sessions().load(&s.id).unwrap();
        assert!(h.iter().all(|m| m.content.iter().all(|b| match b {
            Block::ToolResult { content, .. } => content.chars().count() < 5_000,
            _ => true,
        })));
    }

    #[tokio::test]
    async fn overflow_falls_back_to_compaction_then_gives_up() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(OverflowMock {
            calls: Default::default(),
            max_msgs: 10,
            max_result_chars: usize::MAX,
        });
        let e = overflow_engine(d.path(), b.clone());
        let s = e.new_session(None, d.path()).unwrap();
        let mut seed = vec![];
        for i in 0..8 {
            seed.push(Message::user_text(format!("q{i}")));
            seed.push(Message::assistant_text(format!("a{i}")));
        }
        e.sessions().append(&s.id, &seed).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = e.run_turn(&s.id, "next", tx).await.unwrap();
        assert_eq!(r.text, "ok");
        let h = e.sessions().load(&s.id).unwrap();
        assert!(h[0].text().contains("SUMMARY"));
        assert!(h.len() < 12);

        // A backend that always overflows is retried at most twice, then the error surfaces
        // with an interruption note so the transcript stays well-formed.
        let b2 = Arc::new(OverflowMock {
            calls: Default::default(),
            max_msgs: 0,
            max_result_chars: usize::MAX,
        });
        let d2 = tempfile::tempdir().unwrap();
        let e2 = overflow_engine(d2.path(), b2.clone());
        let s2 = e2.new_session(None, d2.path()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = e2.run_turn(&s2.id, "hi", tx).await.unwrap_err();
        assert_eq!(
            crate::ctl::classify(&err),
            crate::ctl::ErrKind::ContextOverflow
        );
        assert!(b2.calls.lock().unwrap().len() <= 3);
        let h2 = e2.sessions().load(&s2.id).unwrap();
        assert_eq!(h2.last().unwrap().role, crate::types::Role::Assistant);
        assert!(lifecycle::last_turn_interrupted(&h2));
        // And the next turn is not rejected for adjacent user messages.
        let mut hist = h2.clone();
        hist.push(Message::user_text("again"));
        assert_eq!(lifecycle::normalize_history(&mut hist), 0);
    }

    #[test]
    fn create_rate_limit_and_specs() {
        let now = Instant::now();
        for _ in 0..CREATE_LIMIT {
            admit_create("rl-caller", now).unwrap();
        }
        assert!(admit_create("rl-caller", now)
            .unwrap_err()
            .starts_with("rate_limited"));
        assert!(admit_create("rl-caller", now + CREATE_WINDOW + Duration::from_secs(1)).is_ok());
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let ts = tools(&e, "x", d.path());
        assert_eq!(ts.len(), VERBS.len());
        for t in &ts {
            let s = t.spec();
            assert!(s.name.starts_with("session_"));
            assert_eq!(s.input_schema["type"], "object");
        }
        assert!(ts
            .iter()
            .any(|t| t.spec().name == "session_status" && t.read_only()));
        assert!(ts
            .iter()
            .any(|t| t.spec().name == "session_send" && t.requires_approval()));
    }
}
