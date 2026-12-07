//! Driver extensions: mid-turn routing (steer / queue with one collapsing receipt), per-message
//! `/queue` and `/steer` overrides, the extra chat commands (`/model`, `/title`, `/link`, `/yolo`,
//! `/side`, privacy modes), background runs from chat (`spawn` / `bg`), the channel turn ceiling,
//! auto-titling and the inbound spool replay.
use super::super::spool::{notice_text, Spool};
use super::*;
use crate::store::sel::{SecurityEvent, Sel};

const MAX_QUEUE: usize = 20;
const RECEIPT_MAX_ITEMS: usize = 5;
const RECEIPT_ITEM_CHARS: usize = 60;
const MAX_CEILING_CONFIGURABLE: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Privacy {
    #[default]
    Normal,
    /// Blank slate: no memory reads or writes, nothing persisted past each turn.
    Temporary,
    /// Memory reads allowed, writes blocked, transcript discarded when the chat is reset.
    Incognito,
}

use serde::{Deserialize, Serialize};

pub(super) struct Queued {
    pub prompt: String,
    pub shown: String,
}

#[derive(Default)]
pub(super) struct Receipt {
    pub msg_id: Option<String>,
    pub items: Vec<String>,
}

#[derive(Default)]
pub(super) struct Ceiling {
    pub turns: VecDeque<Instant>,
    pub latched: bool,
}

#[derive(Default)]
pub(super) struct ExtState {
    pub queues: HashMap<String, VecDeque<Queued>>,
    pub receipts: HashMap<String, Receipt>,
    pub links: HashMap<String, String>,
    pub privacy: HashMap<String, Privacy>,
    pub ceiling: HashMap<String, Ceiling>,
    pub titled: HashSet<String>,
    /// Background run id -> the chat key that started it.
    pub runs: HashMap<String, String>,
    pub sel: Option<Arc<Sel>>,
}

#[derive(Serialize, Deserialize, Default)]
struct Prefs {
    #[serde(default)]
    links: HashMap<String, String>,
    #[serde(default)]
    privacy: HashMap<String, Privacy>,
}

pub(super) fn load_prefs(st: &mut ExtState, path: &Path) {
    if let Some(p) = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Prefs>(&s).ok())
    {
        st.links = p.links;
        st.privacy = p.privacy;
    }
}

use std::path::Path;

/// The session a chat's turns run in: a linked session, else the namespaced one (with a `-tmp`
/// suffix for temporary chats so nothing mixes with the persistent transcript).
pub(super) fn session_for(d: &Driver, chat: &ChatRef) -> String {
    let st = d.state.lock().unwrap();
    let key = chat.key();
    if let Some(l) = st.ext.links.get(&key) {
        return l.clone();
    }
    let gen = *st.gens.get(&key).unwrap_or(&0);
    let base = session_id_for(chat, gen);
    if st.ext.privacy.get(&key) == Some(&Privacy::Temporary) {
        format!("{base}-tmp")
    } else {
        base
    }
}

// ---------------------------------------------------------------------------------------------
// pure parsers

#[derive(Debug, Clone, PartialEq)]
pub enum Override {
    /// Not an override.
    None,
    /// `/queue <msg>` or `/steer <msg>`: route this one message that way; payload is turn content.
    Mode(QueueMode, String),
    /// `/queue` or `/steer` with nothing after it: answered with usage.
    Bare,
}

fn command_word(first: &str) -> Option<String> {
    let body = first
        .strip_prefix('/')
        .or_else(|| first.strip_prefix('!'))?;
    Some(body.split('@').next().unwrap_or(body).to_ascii_lowercase())
}

pub fn parse_override(text: &str) -> Override {
    let t = text.trim();
    let Some(first) = t.split_whitespace().next() else {
        return Override::None;
    };
    let Some(word) = command_word(first) else {
        return Override::None;
    };
    let Some(mode) = QueueMode::parse(&word) else {
        return Override::None;
    };
    let rest = t[first.len()..].trim();
    if rest.is_empty() {
        Override::Bare
    } else {
        Override::Mode(mode, rest.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpawnCmd {
    Usage,
    Task(String),
    List,
    Status(Option<String>),
    Cancel(String),
    Steer(String, String),
}

/// `spawn <task>` / `bg <task>` (bare words or with a `/` or `!` prefix), plus `spawn list`,
/// `spawn status [id]`, `spawn cancel <id>` and `spawn steer <id> <text>`.
pub fn parse_spawn(text: &str) -> Option<SpawnCmd> {
    let t = text.trim();
    let first = t.split_whitespace().next()?;
    let word = first
        .strip_prefix('/')
        .or_else(|| first.strip_prefix('!'))
        .unwrap_or(first);
    let word = word.split('@').next().unwrap_or(word).to_ascii_lowercase();
    if word != "spawn" && word != "bg" {
        return None;
    }
    let rest = t[first.len()..].trim();
    if rest.is_empty() {
        return Some(SpawnCmd::Usage);
    }
    let mut it = rest.splitn(2, char::is_whitespace);
    let sub = it.next().unwrap_or("").to_ascii_lowercase();
    let arg = it.next().unwrap_or("").trim();
    Some(match sub.as_str() {
        "list" | "ls" if arg.is_empty() => SpawnCmd::List,
        "status" => SpawnCmd::Status((!arg.is_empty()).then(|| arg.to_string())),
        "cancel" | "stop" if !arg.is_empty() && !arg.contains(char::is_whitespace) => {
            SpawnCmd::Cancel(arg.to_string())
        }
        "steer" => {
            let mut p = arg.splitn(2, char::is_whitespace);
            match (p.next(), p.next().map(str::trim)) {
                (Some(id), Some(msg)) if !id.is_empty() && !msg.is_empty() => {
                    SpawnCmd::Steer(id.to_string(), msg.to_string())
                }
                _ => SpawnCmd::Usage,
            }
        }
        _ => SpawnCmd::Task(rest.to_string()),
    })
}

pub(super) fn one_line(s: &str, n: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > n {
        format!("{}\u{2026}", flat.chars().take(n).collect::<String>())
    } else {
        flat
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Queued,
    Answering,
    Cancelled,
}

fn receipt_text(phase: Phase, items: &[String]) -> String {
    let n = items.len();
    let mut shown: Vec<String> = items
        .iter()
        .take(RECEIPT_MAX_ITEMS)
        .map(|i| format!("\"{i}\""))
        .collect();
    if n > RECEIPT_MAX_ITEMS {
        shown.push(format!("\u{2026}and {} more", n - RECEIPT_MAX_ITEMS));
    }
    let head = match phase {
        Phase::Queued => "\u{23f3} Queued",
        Phase::Answering => "\u{25b6}\u{fe0f} Now answering",
        Phase::Cancelled => "\u{1f6d1} Cancelled",
    };
    format!("{head} ({n}): {}", shown.join(" \u{b7} "))
}

const INCOGNITO_BLOCKED: &[&str] = &[
    "remember",
    "learn",
    "learn_*",
    "lesson_*",
    "memory_add*",
    "memory_write*",
    "memory_pin*",
    "memory_forget*",
    "memory_remove*",
    "knowledge_add*",
];
const TEMPORARY_BLOCKED: &[&str] = &[
    "remember",
    "recall",
    "learn",
    "learn_*",
    "lesson*",
    "memory_*",
    "knowledge_*",
    "session_search*",
];

fn ceiling_limits(cfg: &MessagingConfig) -> (u32, Duration) {
    let env = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    let limit = env("DEV_TEAM_CHANNEL_TURN_CEILING")
        .map(|n| n as u32)
        .unwrap_or(cfg.turn_ceiling)
        .min(MAX_CEILING_CONFIGURABLE);
    let win = env("DEV_TEAM_CHANNEL_TURN_WINDOW_SECS").unwrap_or(cfg.turn_ceiling_window_secs);
    (limit, Duration::from_secs(win.max(1)))
}

enum Ceil {
    Ok,
    /// Refused; the bool says whether this refusal is the one to announce.
    Refused(bool),
}

impl Driver {
    // ------------------------------------------------------------------------------ plumbing

    pub(super) fn is_owner(&self, m: &InboundMessage) -> bool {
        self.cfg
            .policy(&m.chat.transport)
            .and_then(|p| p.owner_id())
            .is_some_and(|o| o == m.sender)
    }

    pub(super) fn audit(&self, action: &str, chat: &ChatRef, sender: &str, detail: &str) {
        let sel = self.state.lock().unwrap().ext.sel.clone();
        if let Some(sel) = sel {
            let mut ev = SecurityEvent::new("messaging", action, "ok")
                .with_source(&chat.transport)
                .with_resources(&format!("{} {detail}", chat.key()));
            ev.caller_identity = sender.to_string();
            let _ = sel.append(ev);
        }
    }

    /// Record security-relevant chat commands (yolo, link) in the SEL.
    pub fn set_sel(&self, sel: Sel) {
        self.state.lock().unwrap().ext.sel = Some(Arc::new(sel));
    }

    pub(super) fn save_prefs(&self) {
        let Some(p) = &self.state_path else { return };
        let st = self.state.lock().unwrap();
        let prefs = Prefs {
            links: st.ext.links.clone(),
            privacy: st.ext.privacy.clone(),
        };
        drop(st);
        if let Ok(b) = serde_json::to_vec(&prefs) {
            let _ = crate::store::atomic_write(&p.with_file_name("prefs.json"), &b);
        }
    }

    fn privacy_of(&self, chat: &ChatRef) -> Privacy {
        *self
            .state
            .lock()
            .unwrap()
            .ext
            .privacy
            .get(&chat.key())
            .unwrap_or(&Privacy::Normal)
    }

    pub(super) fn is_temporary(&self, chat: &ChatRef) -> bool {
        self.privacy_of(chat) == Privacy::Temporary
    }

    /// State a chat sheds on `/new`: queued messages, privacy mode, the turn-ceiling latch, link.
    pub(super) fn reset_chat(&self, chat: &ChatRef, old_sid: &str) {
        let key = chat.key();
        let privacy = {
            let mut st = self.state.lock().unwrap();
            st.ext.queues.remove(&key);
            st.ext.receipts.remove(&key);
            st.ext.ceiling.remove(&key);
            st.ext.titled.remove(old_sid);
            st.ext.links.remove(&key);
            st.ext.privacy.remove(&key).unwrap_or_default()
        };
        self.approver.set_yolo(chat, false);
        // A restricted chat leaves no transcript behind once it is reset.
        if privacy != Privacy::Normal {
            self.runner.discard_session(old_sid);
        }
        self.save_prefs();
    }

    pub(super) fn status_extra(&self, chat: &ChatRef) -> String {
        let key = chat.key();
        let (queued, link, privacy) = {
            let st = self.state.lock().unwrap();
            (
                st.ext.queues.get(&key).map(|q| q.len()).unwrap_or(0),
                st.ext.links.get(&key).cloned(),
                st.ext.privacy.get(&key).copied().unwrap_or_default(),
            )
        };
        let sid = self.session_id(chat);
        format!(
            "queue: {} ({:?})\nmodel: {}\nprivacy: {:?}\nyolo: {}\nlinked: {}",
            queued,
            self.cfg.queue_mode,
            self.runner
                .model(&sid)
                .unwrap_or_else(|| "(agent default)".into()),
            privacy,
            if self.approver.is_yolo(chat) {
                "on"
            } else {
                "off"
            },
            link.unwrap_or_else(|| "no".into()),
        )
    }

    fn ceiling_check(&self, key: &str) -> Ceil {
        let (limit, window) = ceiling_limits(&self.cfg);
        if limit == 0 {
            return Ceil::Ok;
        }
        let mut st = self.state.lock().unwrap();
        let c = st.ext.ceiling.entry(key.to_string()).or_default();
        if c.latched {
            return Ceil::Refused(false);
        }
        let now = Instant::now();
        while c
            .turns
            .front()
            .is_some_and(|t| now.duration_since(*t) > window)
        {
            c.turns.pop_front();
        }
        if c.turns.len() >= limit as usize {
            c.latched = true;
            return Ceil::Refused(true);
        }
        c.turns.push_back(now);
        Ceil::Ok
    }

    // ------------------------------------------------------------------------------ spool

    /// Stop running new messages; spool them instead (call at shutdown).
    pub fn begin_shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn set_spool(&self, sp: Arc<Spool>) {
        *self.spool.lock().unwrap() = Some(sp);
    }

    /// Tell each user whose message was spooled at the last shutdown that it was never processed.
    /// At-least-once: an entry is removed only after its notice was sent; an unreachable transport
    /// holds it. Returns how many notices went out.
    pub async fn replay_spool(self: &Arc<Self>) -> usize {
        let Some(sp) = self.spool.lock().unwrap().clone() else {
            return 0;
        };
        let mut n = 0;
        while let Some(e) = sp.peek_next() {
            let Some(t) = self.transport(&e.chat.transport) else {
                break;
            };
            let text = crate::redact::redact(&notice_text(&e));
            if t.send(&e.chat, &text).await.is_err() {
                break;
            }
            sp.remove_first();
            n += 1;
        }
        n
    }

    // ------------------------------------------------------------------------------ the turn

    async fn update_receipt(&self, chat: &ChatRef, key: &str, phase: Phase) {
        let Some(t) = self.transport(&chat.transport) else {
            return;
        };
        let (items, msg_id) = {
            let st = self.state.lock().unwrap();
            match st.ext.receipts.get(key) {
                Some(r) => (r.items.clone(), r.msg_id.clone()),
                None => return,
            }
        };
        let text = crate::redact::redact(&receipt_text(phase, &items));
        let mut new_id = msg_id.clone();
        let edited = match &msg_id {
            Some(id) => t.edit(chat, id, &text).await.is_ok(),
            None => false,
        };
        if !edited {
            match t.send(chat, &text).await {
                Ok(id) => new_id = id,
                Err(e) => tracing::warn!("{}: receipt send failed: {e:#}", chat.transport),
            }
        }
        let mut st = self.state.lock().unwrap();
        if phase == Phase::Queued {
            if let Some(r) = st.ext.receipts.get_mut(key) {
                r.msg_id = new_id;
            }
        } else {
            // The receipt is edited, never deleted; a finished one is retired so the next
            // mid-turn message opens a fresh bubble.
            st.ext.receipts.remove(key);
        }
    }

    /// Admit one inbound message as a turn, steer it into the running turn, or queue it.
    pub(super) async fn run_inbound_turn(
        self: &Arc<Self>,
        m: &InboundMessage,
        policy: &Option<ChannelPolicyCfg>,
        ovr: Option<QueueMode>,
        prompt: String,
        body: String,
    ) {
        let key = m.chat.key();
        let mode = ovr.unwrap_or(self.cfg.queue_mode);
        let mut tried_steer = false;
        let mut cancel = loop {
            let c = CancelToken::new();
            let busy = {
                let mut st = self.state.lock().unwrap();
                let busy = st.inflight.contains_key(&key);
                if !busy {
                    st.inflight.insert(key.clone(), c.clone());
                }
                busy
            };
            if !busy {
                break c;
            }
            if mode == QueueMode::Steer && !tried_steer {
                tried_steer = true;
                let sid = self.session_id(&m.chat);
                if self.runner.steer(&sid, &prompt).await {
                    self.say(&m.chat, "\u{21aa} Added to the running turn.")
                        .await;
                    return;
                }
            }
            // Queue: re-check busy under the lock so a turn that just ended is not missed.
            let queued = {
                let mut st = self.state.lock().unwrap();
                if !st.inflight.contains_key(&key) {
                    None
                } else {
                    let q = st.ext.queues.entry(key.clone()).or_default();
                    if q.len() >= MAX_QUEUE {
                        Some(false)
                    } else {
                        let shown = one_line(&body, RECEIPT_ITEM_CHARS);
                        q.push_back(Queued {
                            prompt: prompt.clone(),
                            shown: shown.clone(),
                        });
                        st.ext
                            .receipts
                            .entry(key.clone())
                            .or_default()
                            .items
                            .push(shown);
                        Some(true)
                    }
                }
            };
            match queued {
                None => continue,
                Some(false) => {
                    self.say(
                        &m.chat,
                        "The queue is full; send /stop to cancel the running turn.",
                    )
                    .await;
                    return;
                }
                Some(true) => {
                    self.update_receipt(&m.chat, &key, Phase::Queued).await;
                    return;
                }
            }
        };

        let agent = self
            .agent_override(&m.chat)
            .or_else(|| policy.as_ref().and_then(|p| p.agent.clone()))
            .unwrap_or_else(|| self.cfg.agent.clone());
        let mut prompt = prompt;
        let mut first = true;
        loop {
            // Channel turn ceiling: counts turns, never asks who sent the message.
            if let Ceil::Refused(announce) = self.ceiling_check(&key) {
                let dropped = {
                    let mut st = self.state.lock().unwrap();
                    st.inflight.remove(&key);
                    st.ext.queues.remove(&key).map(|q| q.len()).unwrap_or(0)
                };
                if dropped > 0 {
                    self.update_receipt(&m.chat, &key, Phase::Cancelled).await;
                }
                if announce {
                    let (limit, window) = ceiling_limits(&self.cfg);
                    self.say(
                        &m.chat,
                        &format!(
                            "This conversation reached its limit of {limit} turns per {} minutes, so I have stopped answering here. Start a fresh conversation to continue.",
                            (window.as_secs() / 60).max(1)
                        ),
                    )
                    .await;
                }
                return;
            }
            let privacy = self.privacy_of(&m.chat);
            let sid = self.session_id(&m.chat);
            if privacy != Privacy::Normal {
                let tools = match privacy {
                    Privacy::Temporary => TEMPORARY_BLOCKED,
                    _ => INCOGNITO_BLOCKED,
                };
                let _ = self
                    .runner
                    .set_blocked_tools(&sid, tools.iter().map(|s| s.to_string()).collect());
            }
            let res = self
                .run_scoped(&m.chat, &agent, &prompt, cancel.clone())
                .await;
            if privacy == Privacy::Temporary {
                self.runner.discard_session(&sid);
            }
            let timed_out = res
                .as_ref()
                .err()
                .is_some_and(|e| e.downcast_ref::<TurnTimeout>().is_some());
            let was_cancelled = cancel.is_cancelled() && !timed_out;
            match res {
                _ if was_cancelled => self.say(&m.chat, "Stopped.").await,
                Ok(reply) => {
                    if m.chat.thread.is_some() {
                        self.state.lock().unwrap().followed.insert(key.clone());
                    }
                    if first && privacy != Privacy::Temporary {
                        self.auto_title(&m.chat, &sid, &body);
                    }
                    self.say(&m.chat, &reply).await
                }
                Err(e) => {
                    let msg: String = crate::redact::redact(&format!("{e:#}"))
                        .chars()
                        .take(300)
                        .collect();
                    self.say(&m.chat, &format!("The turn failed: {msg}")).await
                }
            }
            first = false;
            // Drain: everything queued behind this turn runs as ONE combined turn.
            enum Next {
                Done,
                Cancelled,
                Combined(String),
            }
            let next = {
                let mut st = self.state.lock().unwrap();
                let q = st.ext.queues.remove(&key).unwrap_or_default();
                if was_cancelled && !q.is_empty() {
                    st.inflight.remove(&key);
                    Next::Cancelled
                } else if q.is_empty() {
                    st.inflight.remove(&key);
                    Next::Done
                } else {
                    let c = CancelToken::new();
                    st.inflight.insert(key.clone(), c.clone());
                    cancel = c;
                    let combined = q
                        .iter()
                        .map(|x| x.prompt.as_str())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    Next::Combined(combined)
                }
            };
            match next {
                Next::Done => return,
                Next::Cancelled => {
                    self.update_receipt(&m.chat, &key, Phase::Cancelled).await;
                    return;
                }
                Next::Combined(p) => {
                    self.update_receipt(&m.chat, &key, Phase::Answering).await;
                    prompt = p;
                }
            }
        }
    }

    /// Name a conversation after its first message unless a person already did.
    fn auto_title(&self, chat: &ChatRef, sid: &str, first_text: &str) {
        {
            let mut st = self.state.lock().unwrap();
            if !st.ext.titled.insert(sid.to_string()) {
                return;
            }
        }
        if self.runner.title(sid).is_some_and(|t| !t.trim().is_empty()) {
            return;
        }
        let head = one_line(first_text, 50);
        if head.is_empty() {
            return;
        }
        let _ = self
            .runner
            .set_title(sid, &format!("{}: {head}", chat.transport));
    }

    // ------------------------------------------------------------------------------ commands

    pub(super) async fn ext_command(
        &self,
        m: &InboundMessage,
        cmd: &str,
        rest: &str,
    ) -> Option<String> {
        let chat = &m.chat;
        let key = chat.key();
        let sid = self.session_id(chat);
        Some(match cmd {
            "queue" => "Usage: /queue <message>. Holds that one message and answers it after the running turn.".to_string(),
            "steer" => "Usage: /steer <message>. Folds that one message into the running turn.".to_string(),
            "model" => {
                if rest.is_empty() {
                    return Some(format!(
                        "model: {}",
                        self.runner
                            .model(&sid)
                            .unwrap_or_else(|| "(agent default)".into())
                    ));
                }
                if !self.is_owner(m) {
                    return Some("Only the channel owner can change the model.".into());
                }
                let clear = matches!(rest.to_ascii_lowercase().as_str(), "default" | "reset" | "clear");
                let valid = rest.len() <= 200
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || ".:/_-".contains(c));
                if !clear && !valid {
                    return Some("That is not a model id or alias.".into());
                }
                match self.runner.set_model(&sid, (!clear).then_some(rest)) {
                    Ok(()) if clear => "Model reset to the agent default.".into(),
                    Ok(()) => format!("Model set to {rest} for this chat."),
                    Err(e) => format!("Could not change the model: {e:#}"),
                }
            }
            "title" => {
                if rest.is_empty() {
                    return Some(format!(
                        "title: {}",
                        self.runner.title(&sid).unwrap_or_else(|| "(none)".into())
                    ));
                }
                let t = one_line(rest, 80);
                match self.runner.set_title(&sid, &t) {
                    Ok(()) => {
                        self.state.lock().unwrap().ext.titled.insert(sid);
                        format!("Title set to \"{t}\".")
                    }
                    Err(_) => "There is no session to title yet; send a message first.".into(),
                }
            }
            "link" => {
                if !self.is_owner(m) {
                    return Some("Only the channel owner can link a session.".into());
                }
                let target = rest.trim();
                let valid = !target.is_empty()
                    && target.len() <= 80
                    && target
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
                if !valid {
                    return Some("Usage: /link <session-id>".into());
                }
                if !self.runner.session_exists(target) {
                    return Some(format!("No session named {target}."));
                }
                self.state
                    .lock()
                    .unwrap()
                    .ext
                    .links
                    .insert(key.clone(), target.to_string());
                self.save_prefs();
                self.audit("link", chat, &m.sender, target);
                format!("This chat is now linked to session {target}. /unlink to go back.")
            }
            "unlink" => {
                if !self.is_owner(m) {
                    return Some("Only the channel owner can unlink a session.".into());
                }
                let had = self.state.lock().unwrap().ext.links.remove(&key).is_some();
                self.save_prefs();
                if had {
                    self.audit("unlink", chat, &m.sender, "");
                    "Unlinked; this chat uses its own session again.".into()
                } else {
                    "This chat is not linked to a session.".into()
                }
            }
            "yolo" => {
                if !self.is_owner(m) {
                    return Some("Only the channel owner can change approvals.".into());
                }
                let want = match rest.to_ascii_lowercase().as_str() {
                    "" => !self.approver.is_yolo(chat),
                    "on" | "yes" | "true" => true,
                    "off" | "no" | "false" => false,
                    _ => return Some("Usage: /yolo [on|off]".into()),
                };
                self.approver.set_yolo(chat, want);
                self.audit(if want { "yolo_on" } else { "yolo_off" }, chat, &m.sender, "");
                if want {
                    "Auto-approve is ON for this chat: tool calls that would ask are approved. Hard deny rules still apply. /yolo off to stop; /new also clears it.".into()
                } else {
                    "Auto-approve is off.".into()
                }
            }
            "temporary" | "incognito" => {
                let mode = if cmd == "temporary" {
                    Privacy::Temporary
                } else {
                    Privacy::Incognito
                };
                {
                    let mut st = self.state.lock().unwrap();
                    // Only ever stricter: incognito never relaxes a temporary chat.
                    let cur = st.ext.privacy.get(&key).copied().unwrap_or_default();
                    if cur != Privacy::Temporary {
                        st.ext.privacy.insert(key.clone(), mode);
                    }
                }
                self.save_prefs();
                self.audit("privacy", chat, &m.sender, cmd);
                match self.privacy_of(chat) {
                    Privacy::Temporary => "Temporary chat: no memory is read or written and nothing is kept after each answer. /new ends it.".into(),
                    _ => "Incognito chat: memory can be read but not written; the transcript is discarded when you /new.".into(),
                }
            }
            "side" | "btw" => {
                if rest.is_empty() {
                    return Some("Usage: /side <question> (answered without touching the conversation).".into());
                }
                if !self.runner.session_exists(&sid) {
                    return Some("Nothing to ask about yet; send a message first.".into());
                }
                let timeout = Duration::from_secs(self.cfg.turn_timeout_secs.max(1));
                match tokio::time::timeout(timeout, self.runner.side(&sid, rest)).await {
                    Ok(Ok(a)) => a,
                    Ok(Err(e)) => format!("The side question failed: {e:#}"),
                    Err(_) => "The side question timed out.".into(),
                }
            }
            _ => return None,
        })
    }

    pub(super) async fn spawn_command(
        self: &Arc<Self>,
        m: &InboundMessage,
        cmd: SpawnCmd,
    ) -> String {
        let key = m.chat.key();
        let mine = |id: &str| self.state.lock().unwrap().ext.runs.get(id) == Some(&key);
        match cmd {
            SpawnCmd::Usage => "Usage: `spawn <task>` or `bg <task>` starts a background run; `spawn list`, `spawn status [id]`, `spawn cancel <id>`, `spawn steer <id> <text>`.".into(),
            SpawnCmd::Task(task) => {
                let agent = self
                    .cfg
                    .policy(&m.chat.transport)
                    .and_then(|p| p.agent.clone())
                    .unwrap_or_else(|| self.cfg.agent.clone());
                let id = match CURRENT_CHAT
                    .scope(m.chat.clone(), self.runner.spawn(&agent, &task))
                    .await
                {
                    Ok(id) => id,
                    Err(e) => return format!("Could not start the run: {e:#}"),
                };
                self.state
                    .lock()
                    .unwrap()
                    .ext
                    .runs
                    .insert(id.clone(), key.clone());
                let (d, chat, rid) = (self.clone(), m.chat.clone(), id.clone());
                tokio::spawn(async move {
                    if let Some(v) = d.runner.run_wait(&rid).await {
                        d.say(&chat, &run_done_text(&v)).await;
                    }
                });
                format!("Started run {id} in the background. The result will be posted here when it finishes (`spawn status {id}`).")
            }
            SpawnCmd::List => {
                let ids: Vec<String> = {
                    let st = self.state.lock().unwrap();
                    st.ext
                        .runs
                        .iter()
                        .filter(|(_, k)| **k == key)
                        .map(|(i, _)| i.clone())
                        .collect()
                };
                let mut views: Vec<RunView> =
                    ids.iter().filter_map(|i| self.runner.run_get(i)).collect();
                views.sort_by(|a, b| a.id.cmp(&b.id));
                if views.is_empty() {
                    return "No background runs from this chat.".into();
                }
                views
                    .iter()
                    .map(|v| format!("{} [{}] {}", v.id, v.state, one_line(&v.prompt, 70)))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            SpawnCmd::Status(None) => {
                let ids: Vec<String> = {
                    let st = self.state.lock().unwrap();
                    st.ext
                        .runs
                        .iter()
                        .filter(|(_, k)| **k == key)
                        .map(|(i, _)| i.clone())
                        .collect()
                };
                let views: Vec<RunView> = ids.iter().filter_map(|i| self.runner.run_get(i)).collect();
                let running = views.iter().filter(|v| !v.terminal).count();
                format!("{} run(s) from this chat: {} active, {} finished.", views.len(), running, views.len() - running)
            }
            SpawnCmd::Status(Some(id)) => {
                if !mine(&id) {
                    return format!("No run {id} from this chat.");
                }
                match self.runner.run_get(&id) {
                    Some(v) if v.terminal => run_done_text(&v),
                    Some(v) => format!("Run {} is {} ({:.0}s): {}", v.id, v.state, v.elapsed_secs, one_line(&v.prompt, 80)),
                    None => format!("Run {id} is no longer tracked."),
                }
            }
            SpawnCmd::Cancel(id) => {
                if !mine(&id) {
                    return format!("No run {id} from this chat.");
                }
                if self.runner.run_cancel(&id) {
                    format!("Cancelling run {id}.")
                } else {
                    format!("Run {id} is not running.")
                }
            }
            SpawnCmd::Steer(id, text) => {
                if !mine(&id) {
                    return format!("No run {id} from this chat.");
                }
                match self.runner.run_steer(&id, &text) {
                    Ok(msg) => format!("Run {id}: {msg}"),
                    Err(e) => format!("Could not steer run {id}: {e:#}"),
                }
            }
        }
    }
}

fn run_done_text(v: &RunView) -> String {
    let body = match (&v.result, &v.error) {
        (Some(r), _) if !r.trim().is_empty() => r.clone(),
        (_, Some(e)) => format!("error: {e}"),
        _ => "(no output)".to_string(),
    };
    let body: String = body.chars().take(3000).collect();
    format!("Run {} {}:\n{}", v.id, v.state, body)
}

impl ChatApprover {
    pub fn is_yolo(&self, chat: &ChatRef) -> bool {
        self.yolo.lock().unwrap().contains(&chat.key())
    }
    pub fn set_yolo(&self, chat: &ChatRef, on: bool) {
        let mut y = self.yolo.lock().unwrap();
        if on {
            y.insert(chat.key());
        } else {
            y.remove(&chat.key());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{cfg_with, msg, MockTransport};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    /// Transport that can edit and records both.
    #[derive(Default)]
    struct EditMock {
        sent: Mutex<Vec<String>>,
        edits: Mutex<Vec<(String, String)>>,
        seq: AtomicUsize,
        mode: Mutex<Option<render::TableMode>>,
    }
    use super::super::super::render;
    #[async_trait]
    impl Transport for EditMock {
        fn name(&self) -> &str {
            "telegram"
        }
        fn max_chars(&self) -> usize {
            4000
        }
        async fn send(&self, _: &ChatRef, text: &str) -> Result<Option<String>> {
            self.sent.lock().unwrap().push(text.to_string());
            Ok(Some(format!(
                "m{}",
                self.seq.fetch_add(1, Ordering::SeqCst)
            )))
        }
        async fn edit(&self, _: &ChatRef, id: &str, text: &str) -> Result<()> {
            self.edits
                .lock()
                .unwrap()
                .push((id.to_string(), text.to_string()));
            Ok(())
        }
        fn table_mode(&self) -> render::TableMode {
            self.mode.lock().unwrap().unwrap_or(render::TableMode::Auto)
        }
    }

    /// Runner whose turns block on a gate until released; records everything.
    #[derive(Default)]
    struct Stub {
        calls: Mutex<Vec<(String, String)>>,
        steers: Mutex<Vec<String>>,
        steerable: bool,
        started: AtomicUsize,
        gate: Notify,
        block_first: bool,
        blocked: AtomicUsize,
        titles: Mutex<HashMap<String, String>>,
        models: Mutex<HashMap<String, String>>,
        blocked_tools: Mutex<Vec<String>>,
        discarded: Mutex<Vec<String>>,
        runs: Mutex<Vec<RunView>>,
        sessions: Mutex<HashSet<String>>,
    }
    #[async_trait]
    impl TurnRunner for Stub {
        async fn run(
            &self,
            _agent: &str,
            sid: &str,
            text: &str,
            cancel: CancelToken,
        ) -> Result<String> {
            self.calls
                .lock()
                .unwrap()
                .push((sid.to_string(), text.to_string()));
            self.sessions.lock().unwrap().insert(sid.to_string());
            self.started.fetch_add(1, Ordering::SeqCst);
            if self.block_first && self.blocked.fetch_add(1, Ordering::SeqCst) == 0 {
                tokio::select! {
                    _ = self.gate.notified() => {}
                    _ = cancel.cancelled() => return Err(anyhow!("cancelled")),
                }
            }
            Ok(format!("done: {text}"))
        }
        async fn steer(&self, _sid: &str, text: &str) -> bool {
            if self.steerable {
                self.steers.lock().unwrap().push(text.to_string());
            }
            self.steerable
        }
        fn session_exists(&self, sid: &str) -> bool {
            self.sessions.lock().unwrap().contains(sid) || sid == "dash-7"
        }
        fn title(&self, sid: &str) -> Option<String> {
            self.titles.lock().unwrap().get(sid).cloned()
        }
        fn set_title(&self, sid: &str, t: &str) -> Result<()> {
            if !self.session_exists(sid) {
                return Err(anyhow!("no session"));
            }
            self.titles.lock().unwrap().insert(sid.into(), t.into());
            Ok(())
        }
        fn model(&self, sid: &str) -> Option<String> {
            self.models.lock().unwrap().get(sid).cloned()
        }
        fn set_model(&self, sid: &str, m: Option<&str>) -> Result<()> {
            let mut g = self.models.lock().unwrap();
            match m {
                Some(m) => g.insert(sid.into(), m.into()),
                None => g.remove(sid),
            };
            Ok(())
        }
        fn set_blocked_tools(&self, _sid: &str, t: Vec<String>) -> Result<()> {
            *self.blocked_tools.lock().unwrap() = t;
            Ok(())
        }
        fn discard_session(&self, sid: &str) {
            self.discarded.lock().unwrap().push(sid.to_string());
        }
        async fn side(&self, sid: &str, q: &str) -> Result<String> {
            Ok(format!("side[{sid}]: {q}"))
        }
        async fn spawn(&self, _agent: &str, task: &str) -> Result<String> {
            let mut r = self.runs.lock().unwrap();
            let id = format!("run-{}", r.len() + 1);
            r.push(RunView {
                id: id.clone(),
                state: "running".into(),
                terminal: false,
                prompt: task.into(),
                result: None,
                error: None,
                elapsed_secs: 1.0,
            });
            Ok(id)
        }
        fn run_get(&self, id: &str) -> Option<RunView> {
            self.runs
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.id == id)
                .cloned()
        }
        fn run_cancel(&self, id: &str) -> bool {
            let mut r = self.runs.lock().unwrap();
            match r.iter_mut().find(|r| r.id == id && !r.terminal) {
                Some(x) => {
                    x.state = "cancelled".into();
                    x.terminal = true;
                    true
                }
                None => false,
            }
        }
        fn run_steer(&self, id: &str, text: &str) -> Result<String> {
            self.run_get(id)
                .map(|_| format!("steered with {text}"))
                .ok_or_else(|| anyhow!("no run"))
        }
        async fn run_wait(&self, id: &str) -> Option<RunView> {
            loop {
                match self.run_get(id) {
                    Some(v) if v.terminal => return Some(v),
                    Some(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                    None => return None,
                }
            }
        }
    }

    fn setup(
        cfg: MessagingConfig,
        r: Arc<Stub>,
    ) -> (Arc<Driver>, Arc<EditMock>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(cfg);
        let tr: Transports = Default::default();
        let approver = Arc::new(ChatApprover::new(cfg.clone(), tr.clone()));
        let d = Driver::new(
            cfg,
            r,
            approver,
            tr,
            ChannelHistory::default(),
            Some(dir.path().join("state.json")),
        );
        let t = Arc::new(EditMock::default());
        d.register(t.clone());
        (d, t, dir)
    }

    async fn send(d: &Arc<Driver>, text: &str, id: &str) {
        d.handle(Inbound::Message(msg("telegram", "7", "7", text, id, true)))
            .await;
    }

    async fn wait_started(r: &Stub, n: usize) {
        for _ in 0..500 {
            if r.started.load(Ordering::SeqCst) >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("turn never started");
    }

    fn blocking_stub(steerable: bool) -> Arc<Stub> {
        Arc::new(Stub {
            steerable,
            block_first: true,
            ..Default::default()
        })
    }

    #[test]
    fn override_and_spawn_parsers() {
        assert_eq!(
            parse_override("/queue hello there"),
            Override::Mode(QueueMode::Queue, "hello there".into())
        );
        assert_eq!(
            parse_override("!steer  stop that"),
            Override::Mode(QueueMode::Steer, "stop that".into())
        );
        assert_eq!(
            parse_override("/queue@mybot hi"),
            Override::Mode(QueueMode::Queue, "hi".into())
        );
        assert_eq!(parse_override("/queue"), Override::Bare);
        assert_eq!(parse_override("queue it"), Override::None);
        // The payload is content, never a command.
        assert_eq!(
            parse_override("/queue /new"),
            Override::Mode(QueueMode::Queue, "/new".into())
        );
        assert_eq!(parse_override("hello"), Override::None);

        assert_eq!(
            parse_spawn("spawn fix the bug"),
            Some(SpawnCmd::Task("fix the bug".into()))
        );
        assert_eq!(
            parse_spawn("bg run tests"),
            Some(SpawnCmd::Task("run tests".into()))
        );
        assert_eq!(parse_spawn("/spawn list"), Some(SpawnCmd::List));
        assert_eq!(
            parse_spawn("spawn list files in src"),
            Some(SpawnCmd::Task("list files in src".into()))
        );
        assert_eq!(parse_spawn("spawn status"), Some(SpawnCmd::Status(None)));
        assert_eq!(
            parse_spawn("spawn status run-1"),
            Some(SpawnCmd::Status(Some("run-1".into())))
        );
        assert_eq!(
            parse_spawn("spawn cancel run-1"),
            Some(SpawnCmd::Cancel("run-1".into()))
        );
        assert_eq!(
            parse_spawn("spawn steer run-1 do more"),
            Some(SpawnCmd::Steer("run-1".into(), "do more".into()))
        );
        assert_eq!(parse_spawn("spawn"), Some(SpawnCmd::Usage));
        assert_eq!(parse_spawn("spawning is fun"), None);
        assert_eq!(parse_spawn("hello"), None);
    }

    #[test]
    fn queue_mode_config_normalizes_unknown_to_steer() {
        let c: MessagingConfig = toml::from_str("queue_mode = \"queue\"").unwrap();
        assert_eq!(c.queue_mode, QueueMode::Queue);
        let c: MessagingConfig = toml::from_str("queue_mode = \"bogus\"").unwrap();
        assert_eq!(c.queue_mode, QueueMode::Steer);
        assert_eq!(MessagingConfig::default().queue_mode, QueueMode::Steer);
    }

    #[tokio::test]
    async fn steer_mode_folds_message_into_running_turn() {
        let r = blocking_stub(true);
        let (d, t, _dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move { send(&d2, "first", "1").await });
        wait_started(&r, 1).await;
        send(&d, "also check b", "2").await;
        assert_eq!(*r.steers.lock().unwrap(), vec!["also check b"]);
        assert!(t.sent.lock().unwrap()[0].contains("Added to the running turn"));
        r.gate.notify_one();
        h.await.unwrap();
        assert_eq!(r.started.load(Ordering::SeqCst), 1, "no second turn");
        assert!(t.sent.lock().unwrap().iter().any(|x| x == "done: first"));
    }

    #[tokio::test]
    async fn steer_falls_back_to_queue_when_not_steerable() {
        let r = blocking_stub(false);
        let (d, t, _dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move { send(&d2, "first", "1").await });
        wait_started(&r, 1).await;
        send(&d, "second", "2").await;
        assert!(t.sent.lock().unwrap()[0].starts_with("\u{23f3} Queued (1)"));
        r.gate.notify_one();
        h.await.unwrap();
        assert_eq!(r.started.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn queue_mode_one_receipt_then_one_combined_turn() {
        let r = blocking_stub(true);
        let mut cfg = cfg_with("telegram", &["7"]);
        cfg.queue_mode = QueueMode::Queue;
        let (d, t, _dir) = setup(cfg, r.clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move { send(&d2, "first", "1").await });
        wait_started(&r, 1).await;
        send(&d, "what time is it", "2").await;
        send(&d, "and the weather?", "3").await;
        // The receipt grows in place.
        assert!(t.sent.lock().unwrap()[0].starts_with("\u{23f3} Queued (1): \"what time is it\""));
        let edits = t.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].1,
            "\u{23f3} Queued (2): \"what time is it\" \u{b7} \"and the weather?\""
        );
        assert_eq!(steers(&r), 0, "queue mode never steers");
        r.gate.notify_one();
        h.await.unwrap();
        // ONE combined second turn, receipt flipped (edited, not deleted).
        assert_eq!(r.started.load(Ordering::SeqCst), 2);
        let calls = r.calls.lock().unwrap().clone();
        assert_eq!(calls[1].1, "what time is it\n\nand the weather?");
        let edits = t.edits.lock().unwrap().clone();
        assert!(
            edits
                .last()
                .unwrap()
                .1
                .starts_with("\u{25b6}\u{fe0f} Now answering (2)"),
            "{edits:?}"
        );
        assert!(t
            .sent
            .lock()
            .unwrap()
            .iter()
            .any(|x| x == "done: what time is it\n\nand the weather?"));
    }

    fn steers(r: &Stub) -> usize {
        r.steers.lock().unwrap().len()
    }

    #[tokio::test]
    async fn per_message_overrides_beat_the_configured_mode() {
        // steer default, `/queue` forces a queue.
        let r = blocking_stub(true);
        let (d, t, _dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move { send(&d2, "first", "1").await });
        wait_started(&r, 1).await;
        send(&d, "/queue later please", "2").await;
        assert_eq!(steers(&r), 0);
        assert!(t.sent.lock().unwrap()[0].contains("Queued (1): \"later please\""));
        r.gate.notify_one();
        h.await.unwrap();
        assert_eq!(r.calls.lock().unwrap()[1].1, "later please");
        // queue default, `/steer` forces a steer.
        let r = blocking_stub(true);
        let mut cfg = cfg_with("telegram", &["7"]);
        cfg.queue_mode = QueueMode::Queue;
        let (d, _t, _dir) = setup(cfg, r.clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move { send(&d2, "first", "1").await });
        wait_started(&r, 1).await;
        send(&d, "/steer actually do b", "2").await;
        assert_eq!(*r.steers.lock().unwrap(), vec!["actually do b"]);
        r.gate.notify_one();
        h.await.unwrap();
        assert_eq!(r.started.load(Ordering::SeqCst), 1);
        // Bare directive answers with usage, never reaches the model.
        send(&d, "/queue", "9").await;
        assert_eq!(r.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stop_cancels_receipt_and_drops_queue() {
        let r = blocking_stub(false);
        let mut cfg = cfg_with("telegram", &["7"]);
        cfg.queue_mode = QueueMode::Queue;
        let (d, t, _dir) = setup(cfg, r.clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move { send(&d2, "first", "1").await });
        wait_started(&r, 1).await;
        send(&d, "second", "2").await;
        send(&d, "/stop", "3").await;
        h.await.unwrap();
        assert_eq!(
            r.started.load(Ordering::SeqCst),
            1,
            "queued message never runs"
        );
        let edits = t.edits.lock().unwrap().clone();
        assert!(
            edits
                .last()
                .unwrap()
                .1
                .starts_with("\u{1f6d1} Cancelled (1)"),
            "{edits:?}"
        );
        assert!(t.sent.lock().unwrap().iter().any(|x| x == "Stopped."));
    }

    #[tokio::test]
    async fn receipt_collapses_past_five_items() {
        let items: Vec<String> = (1..=7).map(|i| format!("m{i}")).collect();
        let t = receipt_text(Phase::Queued, &items);
        assert!(t.starts_with("\u{23f3} Queued (7): \"m1\""));
        assert!(t.ends_with("\u{2026}and 2 more"), "{t}");
        assert!(!t.contains("m6"));
    }

    #[tokio::test]
    async fn turn_ceiling_latches_announces_once_and_new_resets() {
        let r = Arc::new(Stub::default());
        let mut cfg = cfg_with("telegram", &["7"]);
        cfg.turn_ceiling = 2;
        let (d, t, _dir) = setup(cfg, r.clone());
        send(&d, "a", "1").await;
        send(&d, "b", "2").await;
        send(&d, "c", "3").await;
        send(&d, "d", "4").await;
        let sent = t.sent.lock().unwrap().clone();
        assert_eq!(r.started.load(Ordering::SeqCst), 2);
        assert_eq!(
            sent.iter()
                .filter(|x| x.contains("reached its limit"))
                .count(),
            1,
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|x| x.contains("/new")),
            "refusal quotes no command"
        );
        send(&d, "/new", "5").await;
        send(&d, "e", "6").await;
        assert_eq!(r.started.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn model_title_link_and_owner_gates() {
        let r = Arc::new(Stub::default());
        let mut cfg = cfg_with("telegram", &["7", "8"]);
        cfg.telegram.policy.owner = Some("7".into());
        let (d, t, _dir) = setup(cfg, r.clone());
        send(&d, "hello", "1").await;
        let sid = d.session_id(&ChatRef::new("telegram", "7", None));
        // Auto-title from the first message.
        assert_eq!(
            r.titles.lock().unwrap().get(&sid).unwrap(),
            "telegram: hello"
        );
        send(&d, "/title Better name", "2").await;
        assert_eq!(r.titles.lock().unwrap().get(&sid).unwrap(), "Better name");
        // Model: owner sets, query shows, `default` clears.
        send(&d, "/model sonnet", "3").await;
        assert_eq!(r.models.lock().unwrap().get(&sid).unwrap(), "sonnet");
        send(&d, "/model", "4").await;
        assert!(t.sent.lock().unwrap().last().unwrap().contains("sonnet"));
        send(&d, "/model bad name!", "5").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("not a model"));
        send(&d, "/model default", "6").await;
        assert!(r.models.lock().unwrap().is_empty());
        // Non-owner cannot change the model, link or yolo.
        let other = |text: &str, id: &str| msg("telegram", "8", "8", text, id, true);
        d.handle(Inbound::Message(other("/model opus", "7"))).await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Only the channel owner"));
        d.handle(Inbound::Message(other("/yolo on", "8"))).await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Only the channel owner"));
        d.handle(Inbound::Message(other("/link dash-7", "9"))).await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Only the channel owner"));
        // Link: unknown session refused, known one re-routes turns, unlink restores.
        send(&d, "/link nope", "10").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("No session named nope"));
        send(&d, "/link dash-7", "11").await;
        assert_eq!(d.session_id(&ChatRef::new("telegram", "7", None)), "dash-7");
        send(&d, "ping", "12").await;
        assert_eq!(r.calls.lock().unwrap().last().unwrap().0, "dash-7");
        send(&d, "/unlink", "13").await;
        assert_eq!(d.session_id(&ChatRef::new("telegram", "7", None)), sid);
    }

    #[tokio::test]
    async fn links_persist_across_restart() {
        let r = Arc::new(Stub::default());
        let (d, _t, dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        send(&d, "/link dash-7", "1").await;
        let cfg = Arc::new(cfg_with("telegram", &["7"]));
        let tr: Transports = Default::default();
        let d2 = Driver::new(
            cfg.clone(),
            r,
            Arc::new(ChatApprover::new(cfg, tr.clone())),
            tr,
            ChannelHistory::default(),
            Some(dir.path().join("state.json")),
        );
        assert_eq!(
            d2.session_id(&ChatRef::new("telegram", "7", None)),
            "dash-7"
        );
    }

    #[tokio::test]
    async fn yolo_is_owner_only_audited_and_cleared_by_new() {
        let r = Arc::new(Stub::default());
        let (d, t, dir) = setup(cfg_with("telegram", &["7"]), r);
        d.set_sel(Sel::at(dir.path().join("sel")));
        let chat = ChatRef::new("telegram", "7", None);
        assert!(!d.approver().is_yolo(&chat));
        send(&d, "/yolo on", "1").await;
        assert!(d.approver().is_yolo(&chat));
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Auto-approve is ON"));
        assert!(d.status_extra(&chat).contains("yolo: on"));
        send(&d, "/yolo off", "2").await;
        assert!(!d.approver().is_yolo(&chat));
        send(&d, "/yolo on", "3").await;
        send(&d, "/new", "4").await;
        assert!(!d.approver().is_yolo(&chat));
        send(&d, "/yolo maybe", "5").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Usage: /yolo"));
        let rows = std::fs::read_dir(dir.path().join("sel")).unwrap().count();
        assert!(rows > 0, "audit rows written");
    }

    #[tokio::test]
    async fn privacy_modes_block_tools_and_discard_sessions() {
        let r = Arc::new(Stub::default());
        let (d, t, _dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        send(&d, "/temporary", "1").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Temporary chat"));
        send(&d, "secret thing", "2").await;
        let (sid, _) = r.calls.lock().unwrap()[0].clone();
        assert!(sid.ends_with("-tmp"), "{sid}");
        assert!(r
            .blocked_tools
            .lock()
            .unwrap()
            .iter()
            .any(|x| x == "memory_*"));
        assert_eq!(
            *r.discarded.lock().unwrap(),
            vec![sid.clone()],
            "ephemeral session removed after the turn"
        );
        // Incognito never relaxes temporary.
        send(&d, "/incognito", "3").await;
        assert_eq!(
            d.privacy_of(&ChatRef::new("telegram", "7", None)),
            Privacy::Temporary
        );
        send(&d, "/new", "4").await;
        assert_eq!(
            d.privacy_of(&ChatRef::new("telegram", "7", None)),
            Privacy::Normal
        );
        // Incognito: reads allowed (memory_* not blocked), writes blocked, discarded on /new.
        send(&d, "/incognito", "5").await;
        send(&d, "hi", "6").await;
        let blocked = r.blocked_tools.lock().unwrap().clone();
        assert!(
            blocked.iter().any(|x| x == "remember") && !blocked.iter().any(|x| x == "memory_*")
        );
        let before = r.discarded.lock().unwrap().len();
        send(&d, "/new", "7").await;
        assert_eq!(r.discarded.lock().unwrap().len(), before + 1);
    }

    #[tokio::test]
    async fn side_question_never_runs_a_turn() {
        let r = Arc::new(Stub::default());
        let (d, t, _dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        send(&d, "/side what is x", "1").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("send a message first"));
        send(&d, "hello", "2").await;
        send(&d, "/btw what is x", "3").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .ends_with("]: what is x"));
        assert_eq!(r.started.load(Ordering::SeqCst), 1);
        send(&d, "/side", "4").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Usage: /side"));
    }

    #[tokio::test]
    async fn spawn_commands_and_completion_post_to_the_chat() {
        let r = Arc::new(Stub::default());
        let (d, t, _dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        send(&d, "spawn investigate flaky test", "1").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Started run run-1"));
        send(&d, "bg second job", "2").await;
        send(&d, "spawn list", "3").await;
        let list = t.sent.lock().unwrap().last().unwrap().clone();
        assert!(
            list.contains("run-1 [running] investigate flaky test") && list.contains("run-2"),
            "{list}"
        );
        send(&d, "spawn status", "4").await;
        assert!(t.sent.lock().unwrap().last().unwrap().contains("2 run(s)"));
        send(&d, "spawn steer run-1 focus on CI", "5").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("steered with focus on CI"));
        send(&d, "spawn cancel run-2", "6").await;
        send(&d, "spawn cancel run-9", "7").await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("No run run-9"));
        // Run 2's cancellation posts a completion note; finishing run 1 posts its result even
        // though the chat is idle.
        {
            let mut v = r.runs.lock().unwrap();
            v[0].state = "done".into();
            v[0].terminal = true;
            v[0].result = Some("it was a race".into());
        }
        for _ in 0..200 {
            if t.sent
                .lock()
                .unwrap()
                .iter()
                .any(|x| x.contains("Run run-1 done:\nit was a race"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let sent = t.sent.lock().unwrap().clone();
        assert!(
            sent.iter()
                .any(|x| x.contains("Run run-1 done:\nit was a race")),
            "{sent:?}"
        );
        assert!(
            sent.iter().any(|x| x.contains("Run run-2 cancelled")),
            "{sent:?}"
        );
        // Another chat cannot see or cancel these runs.
        let other = msg("telegram", "8", "7", "spawn cancel run-1", "8", true);
        let mut c = cfg_with("telegram", &["7"]);
        c.telegram.policy.allow.push("7".into());
        d.handle(Inbound::Message(other)).await;
        assert!(t
            .sent
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("No run run-1 from this chat"));
    }

    #[tokio::test]
    async fn closing_driver_spools_and_replay_notifies_then_clears() {
        let r = Arc::new(Stub::default());
        let (d, t, dir) = setup(cfg_with("telegram", &["7"]), r.clone());
        let sp = Arc::new(Spool::new(dir.path().join("spool.jsonl")));
        d.set_spool(sp.clone());
        send(&d, "before shutdown", "1").await;
        d.begin_shutdown();
        send(&d, "during shutdown\nsecond line", "2").await;
        send(&d, "during shutdown\nsecond line", "2").await; // redelivery: deduped
        assert_eq!(
            r.started.load(Ordering::SeqCst),
            1,
            "the refused message was not run"
        );
        assert_eq!(sp.len(), 1);
        // "Restart": a new driver over the same spool tells the user.
        let (d2, t2, _dir2) = setup(cfg_with("telegram", &["7"]), r.clone());
        d2.set_spool(sp.clone());
        assert_eq!(d2.replay_spool().await, 1);
        let note = t2.sent.lock().unwrap()[0].clone();
        assert!(
            note.contains("never processed") && note.contains("> during shutdown\n> second line"),
            "{note}"
        );
        assert!(sp.is_empty());
        assert_eq!(d2.replay_spool().await, 0);
        let _ = t;
    }

    #[tokio::test]
    async fn unreachable_transport_holds_the_spool_entry() {
        let r = Arc::new(Stub::default());
        let (d, _t, dir) = setup(cfg_with("telegram", &["7"]), r);
        let sp = Arc::new(Spool::new(dir.path().join("spool.jsonl")));
        sp.append(&ChatRef::new("slack", "C1", None), "U1", "1", "hi");
        d.set_spool(sp.clone());
        assert_eq!(d.replay_spool().await, 0, "no slack transport registered");
        assert_eq!(sp.len(), 1, "entry held for the next start");
    }

    #[tokio::test]
    async fn replies_are_table_rendered_and_fence_split_per_target() {
        struct Tbl;
        #[async_trait]
        impl TurnRunner for Tbl {
            async fn run(&self, _: &str, _: &str, t: &str, _: CancelToken) -> Result<String> {
                if t == "table" {
                    Ok("| a | b |\n|---|---|\n| 1 | 2 |\n".into())
                } else {
                    Ok(format!("```py\n{}\n```", "x = 1\n".repeat(400)))
                }
            }
        }
        let cfg = Arc::new(cfg_with("telegram", &["7"]));
        let tr: Transports = Default::default();
        let d = Driver::new(
            cfg.clone(),
            Arc::new(Tbl),
            Arc::new(ChatApprover::new(cfg, tr.clone())),
            tr,
            ChannelHistory::default(),
            None,
        );
        let mt = Arc::new(MockTransport {
            name: "telegram",
            max: 500,
            ..Default::default()
        });
        d.register(mt.clone());
        d.handle(Inbound::Message(msg(
            "telegram", "7", "7", "table", "1", true,
        )))
        .await;
        assert!(!mt.texts()[0].contains('|'), "{:?}", mt.texts());
        d.handle(Inbound::Message(msg(
            "telegram", "7", "7", "code", "2", true,
        )))
        .await;
        let texts = mt.texts();
        assert!(texts.len() > 3);
        for c in &texts[1..texts.len() - 1] {
            assert!(c.starts_with("```py\n") && c.ends_with("```"), "{c:?}");
            assert!(c.chars().count() <= 500);
        }
    }
}
