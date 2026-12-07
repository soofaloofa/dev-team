//! Session lifecycle (port of KiroCrew `session.md` turn admission, `session-control.md`
//! stop/steer/queue semantics, and the history repair the cancel path needs).
//!
//! One process serves many sessions. The [`Registry`] gives every session:
//!
//! * a **per-session mutex** so two turns never interleave on one transcript;
//! * a **cancel handle** and a **steer inbox** for the running turn;
//! * a bounded **queue** of messages to run as later turns;
//! * a **circuit breaker** that refuses new turns after repeated failures (and tells the engine
//!   to reset the backend session handle);
//! * **stop that is safe to re-send**: a repeat stop from the same caller inside a window never
//!   escalates to the destructive variant (queue dropped, process groups killed).
use crate::ctl::{CancelToken, ErrKind, KindError, SteerBox};
use crate::types::{Block, Message, Role};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Queued messages per session.
pub const MAX_QUEUE: usize = 20;
/// Consecutive failed turns that open the breaker.
pub const BREAKER_THRESHOLD: u32 = 5;
/// How long an open breaker refuses new turns.
pub const BREAKER_COOLDOWN: Duration = Duration::from_secs(30);
/// A repeat stop from the same caller inside this window is a retry, never an escalation.
pub const STOP_RETRY_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMode {
    /// Run as the next turn after the current one.
    Queue,
    /// Cut into the running turn (delivered with the next tool results).
    Steer,
}

impl SendMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "queue" => Some(Self::Queue),
            "steer" => Some(Self::Steer),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// The target was idle: the caller must start a turn with this message.
    Idle,
    Steered,
    /// Queued at this 0-based position.
    Queued(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    NotRunning,
    /// Soft stop requested.
    Cancelled,
    /// A cancel is already in flight and this call looks like a retry: nothing escalated.
    AlreadyStopping,
    /// Hard stop: queue and steers dropped, owned process groups killed.
    Escalated {
        dropped: usize,
        killed: usize,
    },
}

#[derive(Debug, Clone)]
pub struct Queued {
    pub text: String,
    /// Session (or caller label) that queued it; `None` for the user.
    pub sender: Option<String>,
    pub at: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct SlotStatus {
    pub running: bool,
    pub stopping: bool,
    pub elapsed_secs: u64,
    pub queue_depth: usize,
    pub pending_steers: usize,
    pub breaker_open_secs: Option<u64>,
    pub failures: u32,
    pub last_error: Option<String>,
    /// Queued messages restored from disk after a restart.
    pub restored_queue: usize,
    /// A turn holds the session's cross-process lock (possibly in another process).
    pub locked: bool,
}

// ------------------------------------------------------------------ breaker

#[derive(Debug, Clone, Default)]
pub struct Breaker {
    fails: u32,
    open_until: Option<Instant>,
}

impl Breaker {
    /// `Err(remaining)` while open.
    pub fn check(&self, now: Instant) -> Result<(), Duration> {
        match self.open_until {
            Some(t) if t > now => Err(t - now),
            _ => Ok(()),
        }
    }
    /// Record a failed turn; true when this failure trips the breaker. After a trip a single
    /// further failure (half-open) trips it again.
    pub fn failure(&mut self, now: Instant) -> bool {
        self.fails += 1;
        if self.fails >= BREAKER_THRESHOLD {
            self.open_until = Some(now + BREAKER_COOLDOWN);
            self.fails = BREAKER_THRESHOLD - 1;
            true
        } else {
            false
        }
    }
    pub fn success(&mut self) {
        self.fails = 0;
        self.open_until = None;
    }
    pub fn failures(&self) -> u32 {
        self.fails
    }
}

// ------------------------------------------------------------------ registry

struct RunInfo {
    cancel: CancelToken,
    steer: SteerBox,
    started: Instant,
    stopping: bool,
}

#[derive(Default)]
struct State {
    run: Option<RunInfo>,
    queue: VecDeque<Queued>,
    breaker: Breaker,
    stops: HashMap<String, Instant>,
    last_error: Option<String>,
    /// Messages reloaded from the persisted queue when the slot was created.
    restored: usize,
}

struct Slot {
    dir: Option<std::path::PathBuf>,
    id: String,
    gate: Arc<tokio::sync::Mutex<()>>,
    st: Mutex<State>,
}

#[derive(Default)]
pub struct Registry {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    /// Hold a cross-process advisory lock (`<sessions>/<id>.turn.lock`) for each turn and persist
    /// queues (`<id>.queue.json`). Only the process-wide registry does.
    /// Directory for turn locks and queue files; `None` = in-process only.
    dir: Option<std::path::PathBuf>,
}

// ------------------------------------------------------------------ cross-process lock

fn lock_path(dir: &std::path::Path, id: &str) -> Option<std::path::PathBuf> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(dir.join(format!("{id}.turn.lock")))
}

/// Pid recorded by the process that holds `id`'s turn lock.
fn lock_holder(path: &std::path::Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.split_whitespace().next().map(String::from))
        .unwrap_or_else(|| "unknown".into())
}

/// True when another file description (this or another process) holds the session's turn lock.
pub fn locked_elsewhere(dir: &std::path::Path, id: &str) -> bool {
    let Some(p) = lock_path(dir, id) else {
        return false;
    };
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&p) else {
        return false;
    };
    match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

/// A held turn lock. flock belongs to the open file *description*, which a sibling thread's
/// `fork()` can briefly duplicate (until its `exec`), so merely closing our fd could leave the
/// lock held. Dropping this unlocks explicitly, releasing it at once whatever the copies.
#[derive(Debug)]
struct TurnLock(std::fs::File);

impl Drop for TurnLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn try_turn_lock(dir: &std::path::Path, id: &str) -> Result<Option<TurnLock>, KindError> {
    let Some(p) = lock_path(dir, id) else {
        return Ok(None);
    };
    if let Some(d) = p.parent() {
        if std::fs::create_dir_all(d).is_err() {
            return Ok(None);
        }
    }
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&p)
    else {
        return Ok(None);
    };
    for attempt in 0..6 {
        match f.try_lock() {
            Ok(()) => {
                use std::io::Write;
                let mut w = &f;
                let _ = f.set_len(0);
                let _ = writeln!(
                    w,
                    "{} {}",
                    std::process::id(),
                    chrono::Utc::now().to_rfc3339()
                );
                return Ok(Some(TurnLock(f)));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            Err(_) => return Ok(None),
        }
    }
    Err(KindError::new(
        ErrKind::Other,
        format!(
            "session {id} busy in pid {} (a turn is running in another process)",
            lock_holder(&p)
        ),
    ))
}

fn queue_path(dir: &std::path::Path, id: &str) -> Option<std::path::PathBuf> {
    lock_path(dir, id).map(|p| p.with_file_name(format!("{id}.queue.json")))
}

fn persist_queue(dir: &Option<std::path::PathBuf>, id: &str, q: &VecDeque<Queued>) {
    let Some(dir) = dir else { return };
    let Some(p) = queue_path(dir, id) else { return };
    if q.is_empty() {
        let _ = std::fs::remove_file(&p);
        return;
    }
    let rows: Vec<serde_json::Value> = q
        .iter()
        .map(|x| serde_json::json!({"text": x.text, "sender": x.sender}))
        .collect();
    if let Ok(b) = serde_json::to_vec(&rows) {
        let _ = crate::store::atomic_write(&p, &b);
    }
}

fn load_queue(dir: &std::path::Path, id: &str) -> VecDeque<Queued> {
    let Some(p) = queue_path(dir, id) else {
        return VecDeque::new();
    };
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            Some(Queued {
                text: r.get("text")?.as_str()?.to_string(),
                sender: r.get("sender").and_then(|x| x.as_str()).map(String::from),
                at: Instant::now(),
            })
        })
        .collect()
}

/// The process-wide registry (one runtime process serves many sessions).
pub fn global() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Registry::durable_in(None))
}

/// Result of a turn, for breaker accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed(ErrKind, String),
}

impl Outcome {
    pub fn of<T>(r: &anyhow::Result<T>) -> Self {
        match r {
            Ok(_) => Outcome::Ok,
            Err(e) => Outcome::Failed(crate::ctl::classify(e), format!("{e:#}")),
        }
    }
}

/// Admission to run one turn. Holds the per-session mutex; dropping it releases the session.
pub struct Turn {
    slot: Arc<Slot>,
    _permit: tokio::sync::OwnedMutexGuard<()>,
    _xlock: Option<TurnLock>,
    pub cancel: CancelToken,
    pub steer: SteerBox,
    finished: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Finish {
    /// The breaker opened on this failure: the engine should reset the backend session handle.
    pub tripped: bool,
    /// Steering messages the backend never consumed, moved to the front of the queue.
    pub requeued_steers: usize,
}

impl Turn {
    /// Release the session and record the outcome.
    pub fn finish(mut self, outcome: &Outcome) -> Finish {
        self.finished = true;
        let mut fin = Finish::default();
        let mut st = self.slot.st.lock().unwrap();
        st.run = None;
        // Unconsumed steers become the next turns, in order, ahead of anything queued.
        let left = self.steer.drain();
        fin.requeued_steers = left.len();
        for t in left.into_iter().rev() {
            st.queue.push_front(Queued {
                text: t,
                sender: None,
                at: Instant::now(),
            });
        }
        if fin.requeued_steers > 0 {
            persist_queue(&self.slot.dir, &self.slot.id, &st.queue);
        }
        match outcome {
            Outcome::Ok => {
                st.breaker.success();
                st.last_error = None;
            }
            // A user stop and an overflow that recovery handles are not session faults.
            Outcome::Failed(ErrKind::Cancelled, _)
            | Outcome::Failed(ErrKind::ContextOverflow, _) => {}
            Outcome::Failed(_, msg) => {
                st.last_error = Some(msg.clone());
                fin.tripped = st.breaker.failure(Instant::now());
            }
        }
        fin
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut st) = self.slot.st.lock() {
                st.run = None;
            }
        }
    }
}

impl Registry {
    /// Registry with cross-process turn locks and durable queues under `dir` (default: the
    /// sessions dir, resolved per call so `DEV_TEAM_HOME` changes are honoured).
    pub fn durable_in(dir: Option<std::path::PathBuf>) -> Self {
        Registry {
            slots: Mutex::default(),
            dir: Some(dir.unwrap_or_default()),
        }
    }
    fn lock_dir(&self) -> Option<std::path::PathBuf> {
        self.dir.as_ref().map(|d| {
            if d.as_os_str().is_empty() {
                crate::paths::sessions_dir()
            } else {
                d.clone()
            }
        })
    }
    fn slot(&self, id: &str) -> Arc<Slot> {
        self.slots
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert_with(|| {
                let mut st = State::default();
                if let Some(d) = self.lock_dir() {
                    st.queue = load_queue(&d, id);
                    st.restored = st.queue.len();
                }
                Arc::new(Slot {
                    dir: self.lock_dir(),
                    id: id.to_string(),
                    gate: Arc::new(tokio::sync::Mutex::new(())),
                    st: Mutex::new(st),
                })
            })
            .clone()
    }

    /// Wait for the session's turn mutex, check the breaker, and register the running turn.
    /// `parent` cancels the turn too (the caller's own token). Errors with `ErrKind::Other` while
    /// the breaker is open.
    pub async fn begin(&self, id: &str, parent: &CancelToken) -> Result<Turn, KindError> {
        let slot = self.slot(id);
        let permit = slot.gate.clone().lock_owned().await;
        let xlock = match self.lock_dir() {
            Some(d) => try_turn_lock(&d, id)?,
            None => None,
        };
        let (cancel, steer) = {
            let mut st = slot.st.lock().unwrap();
            if let Err(rem) = st.breaker.check(Instant::now()) {
                return Err(KindError::new(
                    ErrKind::Other,
                    format!(
                        "session circuit breaker is open after repeated failures (last: {}); retry in {}s",
                        st.last_error.as_deref().unwrap_or("unknown"),
                        rem.as_secs() + 1
                    ),
                ));
            }
            let cancel = parent.child();
            let steer = SteerBox::default();
            st.run = Some(RunInfo {
                cancel: cancel.clone(),
                steer: steer.clone(),
                started: Instant::now(),
                stopping: false,
            });
            (cancel, steer)
        };
        Ok(Turn {
            slot,
            _permit: permit,
            _xlock: xlock,
            cancel,
            steer,
            finished: false,
        })
    }

    pub fn is_live(&self, id: &str) -> bool {
        self.slots
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.st.lock().unwrap().run.is_some())
            .unwrap_or(false)
            || self
                .lock_dir()
                .map(|d| locked_elsewhere(&d, id))
                .unwrap_or(false)
    }

    /// Sessions with a turn running now.
    pub fn live_ids(&self) -> Vec<String> {
        let g = self.slots.lock().unwrap();
        let mut v: Vec<String> = g
            .iter()
            .filter(|(_, s)| s.st.lock().unwrap().run.is_some())
            .map(|(k, _)| k.clone())
            .collect();
        v.sort();
        v
    }

    pub fn status(&self, id: &str) -> SlotStatus {
        let Some(slot) = self.slots.lock().unwrap().get(id).cloned() else {
            return SlotStatus::default();
        };
        let st = slot.st.lock().unwrap();
        let now = Instant::now();
        SlotStatus {
            running: st.run.is_some(),
            stopping: st.run.as_ref().map(|r| r.stopping).unwrap_or(false),
            elapsed_secs: st
                .run
                .as_ref()
                .map(|r| r.started.elapsed().as_secs())
                .unwrap_or(0),
            queue_depth: st.queue.len(),
            pending_steers: st.run.as_ref().map(|r| r.steer.len()).unwrap_or(0),
            breaker_open_secs: st.breaker.check(now).err().map(|d| d.as_secs() + 1),
            failures: st.breaker.failures(),
            last_error: st.last_error.clone(),
            restored_queue: st.restored,
            locked: self
                .lock_dir()
                .map(|d| locked_elsewhere(&d, id))
                .unwrap_or(false),
        }
    }

    /// Deliver `text` to session `id`. Idle sessions are not touched: the caller starts the turn.
    pub fn send(
        &self,
        id: &str,
        text: &str,
        mode: SendMode,
        sender: Option<&str>,
    ) -> Result<SendOutcome, String> {
        let slot = self.slot(id);
        let mut st = slot.st.lock().unwrap();
        let Some(run) = st.run.as_ref() else {
            return Ok(SendOutcome::Idle);
        };
        match mode {
            SendMode::Steer => {
                run.steer.push(text);
                Ok(SendOutcome::Steered)
            }
            SendMode::Queue => {
                if st.queue.len() >= MAX_QUEUE {
                    return Err(format!("queue full ({MAX_QUEUE} messages)"));
                }
                st.queue.push_back(Queued {
                    text: text.to_string(),
                    sender: sender.map(String::from),
                    at: Instant::now(),
                });
                persist_queue(&slot.dir, id, &st.queue);
                Ok(SendOutcome::Queued(st.queue.len() - 1))
            }
        }
    }

    /// Queue behind a session regardless of whether it is running (used to park work).
    pub fn enqueue(&self, id: &str, text: &str, sender: Option<&str>) -> Result<usize, String> {
        let slot = self.slot(id);
        let mut st = slot.st.lock().unwrap();
        if st.queue.len() >= MAX_QUEUE {
            return Err(format!("queue full ({MAX_QUEUE} messages)"));
        }
        st.queue.push_back(Queued {
            text: text.to_string(),
            sender: sender.map(String::from),
            at: Instant::now(),
        });
        persist_queue(&slot.dir, id, &st.queue);
        Ok(st.queue.len() - 1)
    }

    /// Drop queued messages that `sender` put on session `id` (e.g. a finished run's completion
    /// event once the model has already read its result). Returns how many were removed.
    pub fn remove_queued_from(&self, id: &str, sender: &str) -> usize {
        let slot = self.slot(id);
        let mut st = slot.st.lock().unwrap();
        let before = st.queue.len();
        st.queue.retain(|q| q.sender.as_deref() != Some(sender));
        let n = before - st.queue.len();
        if n > 0 {
            persist_queue(&slot.dir, id, &st.queue);
        }
        n
    }

    pub fn pop_queued(&self, id: &str) -> Option<Queued> {
        let slot = self.slot(id);
        let mut st = slot.st.lock().unwrap();
        let q = st.queue.pop_front();
        st.restored = st.restored.saturating_sub(1);
        persist_queue(&slot.dir, id, &st.queue);
        q
    }

    pub fn queue_list(&self, id: &str) -> Vec<Queued> {
        match self.slots.lock().unwrap().get(id) {
            Some(s) => s.st.lock().unwrap().queue.iter().cloned().collect(),
            None => vec![],
        }
    }

    /// Move queue entry `from` to `to`; only entries `caller` queued may move, and only past
    /// other entries it queued (never ahead of a person's waiting message).
    pub fn queue_move(&self, id: &str, from: usize, to: usize, caller: &str) -> Result<(), String> {
        let slot = self.slot(id);
        let mut st = slot.st.lock().unwrap();
        let n = st.queue.len();
        if from >= n || to >= n {
            return Err(format!("index out of range (queue has {n})"));
        }
        if st.queue[from].sender.as_deref() != Some(caller) {
            return Err("only entries you queued can be moved".into());
        }
        let (lo, hi) = (from.min(to), from.max(to));
        for (i, q) in st.queue.iter().enumerate() {
            if i != from && i >= lo && i <= hi && q.sender.as_deref() != Some(caller) {
                return Err("a move may not pass an entry you did not queue".into());
            }
        }
        let item = st.queue.remove(from).unwrap();
        st.queue.insert(to, item);
        persist_queue(&slot.dir, id, &st.queue);
        Ok(())
    }

    pub fn queue_clear(&self, id: &str) -> usize {
        match self.slots.lock().unwrap().get(id) {
            Some(s) => {
                let mut st = s.st.lock().unwrap();
                let n = st.queue.len();
                st.queue.clear();
                st.restored = 0;
                persist_queue(&s.dir, id, &st.queue);
                n
            }
            None => 0,
        }
    }

    pub fn stop(&self, id: &str, caller: &str) -> StopOutcome {
        self.stop_at(id, caller, Instant::now())
    }

    pub fn stop_at(&self, id: &str, caller: &str, now: Instant) -> StopOutcome {
        let Some(slot) = self.slots.lock().unwrap().get(id).cloned() else {
            return StopOutcome::NotRunning;
        };
        let mut guard = slot.st.lock().unwrap();
        let State {
            run, stops, queue, ..
        } = &mut *guard;
        let Some(run) = run.as_mut() else {
            return StopOutcome::NotRunning;
        };
        if !run.stopping {
            run.stopping = true;
            run.cancel.cancel();
            stops.insert(caller.to_string(), now);
            return StopOutcome::Cancelled;
        }
        // A cancel is already in flight. The window is anchored at the caller's first stop and
        // is not extended by the repeats it absorbs.
        if let Some(first) = stops.get(caller) {
            if now.saturating_duration_since(*first) < STOP_RETRY_WINDOW {
                return StopOutcome::AlreadyStopping;
            }
        }
        stops.insert(caller.to_string(), now);
        let dropped = queue.len() + run.steer.drain().len();
        queue.clear();
        persist_queue(&slot.dir, id, queue);
        let killed = crate::runtime::kill_owner(id);
        run.cancel.cancel();
        StopOutcome::Escalated { dropped, killed }
    }
}

// ------------------------------------------------------------------ history repair

/// Make a loaded history safe to send: answer dangling tool calls, then merge adjacent
/// same-role messages (a failed turn can leave a user message with nothing after it).
/// Returns how many fixes were made.
pub fn normalize_history(msgs: &mut Vec<Message>) -> usize {
    let mut fixes = crate::ctl::repair_dangling(msgs);
    let mut out: Vec<Message> = Vec::with_capacity(msgs.len());
    for m in msgs.drain(..) {
        match out.last_mut() {
            Some(prev) if prev.role == m.role => {
                fixes += 1;
                prev.content.extend(m.content);
                if prev.role == Role::User {
                    // Tool results must lead the user message.
                    let (mut results, rest): (Vec<Block>, Vec<Block>) = prev
                        .content
                        .drain(..)
                        .partition(|b| matches!(b, Block::ToolResult { .. }));
                    results.extend(rest);
                    prev.content = results;
                }
            }
            _ => out.push(m),
        }
    }
    *msgs = out;
    fixes
}

/// Shorten every tool result longer than `max_chars` (keeping head and tail). Returns how many
/// were shortened. The cheap first rung of context-overflow recovery.
pub fn shrink_tool_results(msgs: &mut [Message], max_chars: usize) -> usize {
    let mut n = 0;
    for m in msgs.iter_mut() {
        for b in m.content.iter_mut() {
            if let Block::ToolResult { content, .. } = b {
                // Images ride as markers inside the string; cutting through base64 corrupts them.
                let (text, imgs) = crate::computer_use::split_images(content);
                if text.chars().count() > max_chars {
                    let mut c = crate::tools::builtin::truncate_middle(&text, max_chars);
                    for (f, d) in imgs {
                        c.push_str(&format!("\n\u{1f}IMG:{f}:{d}\u{1f}"));
                    }
                    *content = c;
                    n += 1;
                }
            }
        }
    }
    n
}

/// Note appended to the transcript when a turn ended without an assistant reply.
pub fn interruption_note(kind: ErrKind, message: &str) -> String {
    if kind == ErrKind::Cancelled {
        "[turn cancelled by user]".to_string()
    } else {
        format!("[turn interrupted by an error: {message}]")
    }
}

/// True when the transcript's last assistant message is an interruption marker (what
/// `session_retry` requires).
pub fn last_turn_interrupted(msgs: &[Message]) -> bool {
    msgs.iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(|m| {
            let t = m.text();
            t.starts_with("[turn interrupted") || t.starts_with("[turn cancelled")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reg() -> Registry {
        Registry::default()
    }

    #[test]
    fn remove_queued_from_drops_only_that_sender() {
        let r = reg();
        r.enqueue("sq", "event a", Some("run-a")).unwrap();
        r.enqueue("sq", "user text", None).unwrap();
        r.enqueue("sq", "event b", Some("run-b")).unwrap();
        assert_eq!(r.remove_queued_from("sq", "run-a"), 1);
        assert_eq!(r.remove_queued_from("sq", "run-a"), 0);
        let left: Vec<_> = r.queue_list("sq").into_iter().map(|q| q.text).collect();
        assert_eq!(left, ["user text", "event b"]);
    }

    #[test]
    fn queue_persists_and_restores_and_turn_lock_is_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let sess = d.path().join("sessions");
        std::fs::create_dir_all(&sess).unwrap();
        let mk = || Registry::durable_in(Some(sess.clone()));
        let a = mk();
        a.enqueue("sx", "hello", Some("u")).unwrap();
        a.enqueue("sx", "world", None).unwrap();
        let b = mk(); // "restart"
        assert_eq!(b.queue_list("sx").len(), 0); // slot not loaded yet
        assert_eq!(b.status("sx").queue_depth, 0);
        let _ = b.pop_queued("sx").map(|q| assert_eq!(q.text, "hello"));
        assert_eq!(b.queue_list("sx").len(), 1);
        assert_eq!(b.status("sx").restored_queue, 1);
        assert_eq!(b.queue_clear("sx"), 1);
        assert!(!sess.join("sx.queue.json").exists());
        // cross-"process" lock: a second registry cannot begin while the first holds the turn
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let t = a.begin("sl", &CancelToken::new()).await.unwrap();
            assert!(a.is_live("sl") && b.is_live("sl"));
            let e = b.begin("sl", &CancelToken::new()).await.err().unwrap();
            assert!(e.to_string().contains("busy in pid"), "{e}");
            drop(t);
            assert!(!b.is_live("sl"));
            assert!(b.begin("sl", &CancelToken::new()).await.is_ok());
        });
    }

    #[test]
    fn turn_lock_releases_even_when_a_forked_child_holds_a_copy_of_the_fd() {
        let d = tempfile::tempdir().unwrap();
        let lock = try_turn_lock(d.path(), "dup").unwrap().unwrap();
        assert!(locked_elsewhere(d.path(), "dup"));
        // What a child spawned by a sibling thread holds between fork and exec.
        let inherited = lock.0.try_clone().unwrap();
        drop(lock);
        assert!(
            !locked_elsewhere(d.path(), "dup"),
            "released despite the copy"
        );
        drop(inherited);
    }

    #[tokio::test]
    async fn per_session_mutex_serializes_turns() {
        let r = Arc::new(reg());
        let t1 = r.begin("s1", &CancelToken::new()).await.unwrap();
        assert!(r.is_live("s1"));
        // Another session is independent.
        let other = r.begin("s2", &CancelToken::new()).await.unwrap();
        other.finish(&Outcome::Ok);

        let r2 = r.clone();
        let h = tokio::spawn(async move {
            let t = r2.begin("s1", &CancelToken::new()).await.unwrap();
            t.finish(&Outcome::Ok);
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished(), "second turn waits for the first");
        t1.finish(&Outcome::Ok);
        tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap();
        assert!(!r.is_live("s1"));
    }

    #[tokio::test]
    async fn stop_cancels_and_is_safe_to_resend() {
        let r = reg();
        assert_eq!(r.stop("nope", "c"), StopOutcome::NotRunning);
        let t = r.begin("s", &CancelToken::new()).await.unwrap();
        r.send("s", "q1", SendMode::Queue, Some("c")).unwrap();
        let t0 = Instant::now();
        assert_eq!(r.stop_at("s", "c", t0), StopOutcome::Cancelled);
        assert!(t.cancel.is_cancelled());
        // Retry inside the window: no escalation, queue intact.
        assert_eq!(
            r.stop_at("s", "c", t0 + Duration::from_secs(60)),
            StopOutcome::AlreadyStopping
        );
        // The window is anchored, not extended by repeats.
        assert_eq!(
            r.stop_at("s", "c", t0 + Duration::from_secs(110)),
            StopOutcome::AlreadyStopping
        );
        assert_eq!(r.status("s").queue_depth, 1);
        // A different caller's first repeat is its own decision.
        assert!(matches!(
            r.stop_at("s", "other", t0 + Duration::from_secs(5)),
            StopOutcome::AlreadyStopping | StopOutcome::Escalated { .. }
        ));
        // After the window the same caller escalates: queue dropped.
        let o = r.stop_at("s", "c", t0 + Duration::from_secs(130));
        assert!(matches!(o, StopOutcome::Escalated { .. }), "{o:?}");
        assert_eq!(r.status("s").queue_depth, 0);
        t.finish(&Outcome::Failed(ErrKind::Cancelled, "x".into()));
        assert_eq!(r.stop("s", "c"), StopOutcome::NotRunning);
    }

    #[tokio::test]
    async fn parent_cancel_reaches_turn() {
        let r = reg();
        let parent = CancelToken::new();
        let t = r.begin("p", &parent).await.unwrap();
        parent.cancel();
        assert!(t.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn steer_queue_and_leftover_requeue() {
        let r = reg();
        assert_eq!(
            r.send("s", "hi", SendMode::Queue, None).unwrap(),
            SendOutcome::Idle
        );
        let t = r.begin("s", &CancelToken::new()).await.unwrap();
        assert_eq!(
            r.send("s", "a", SendMode::Queue, Some("x")).unwrap(),
            SendOutcome::Queued(0)
        );
        assert_eq!(
            r.send("s", "steer1", SendMode::Steer, None).unwrap(),
            SendOutcome::Steered
        );
        assert_eq!(r.status("s").pending_steers, 1);
        let fin = t.finish(&Outcome::Ok);
        assert_eq!(fin.requeued_steers, 1);
        // Unconsumed steer runs first, then the queued message.
        assert_eq!(r.pop_queued("s").unwrap().text, "steer1");
        assert_eq!(r.pop_queued("s").unwrap().text, "a");
        assert!(r.pop_queued("s").is_none());
    }

    #[tokio::test]
    async fn consumed_steer_is_not_requeued() {
        let r = reg();
        let t = r.begin("s", &CancelToken::new()).await.unwrap();
        r.send("s", "go left", SendMode::Steer, None).unwrap();
        assert_eq!(t.steer.drain(), vec!["go left".to_string()]);
        assert_eq!(t.finish(&Outcome::Ok).requeued_steers, 0);
    }

    #[tokio::test]
    async fn queue_cap_and_move_rules() {
        let r = reg();
        let _t = r.begin("s", &CancelToken::new()).await.unwrap();
        r.send("s", "person", SendMode::Queue, None).unwrap();
        r.send("s", "m1", SendMode::Queue, Some("me")).unwrap();
        r.send("s", "m2", SendMode::Queue, Some("me")).unwrap();
        // m2 may pass m1 but not the person's message.
        r.queue_move("s", 2, 1, "me").unwrap();
        assert_eq!(r.queue_list("s")[1].text, "m2");
        assert!(r.queue_move("s", 2, 0, "me").is_err());
        assert!(
            r.queue_move("s", 0, 1, "me").is_err(),
            "not the caller's entry"
        );
        assert!(r.queue_move("s", 9, 0, "me").is_err());
        for i in 0..MAX_QUEUE {
            if r.send("s", &format!("f{i}"), SendMode::Queue, None)
                .is_err()
            {
                break;
            }
        }
        assert!(r.send("s", "over", SendMode::Queue, None).is_err());
        assert_eq!(r.queue_clear("s"), MAX_QUEUE);
    }

    #[tokio::test]
    async fn circuit_breaker_opens_and_half_open_retrips() {
        let r = reg();
        let fail = Outcome::Failed(ErrKind::Other, "boom".into());
        for i in 0..BREAKER_THRESHOLD {
            let t = r.begin("s", &CancelToken::new()).await.unwrap();
            let f = t.finish(&fail);
            assert_eq!(f.tripped, i + 1 == BREAKER_THRESHOLD);
        }
        let err = r.begin("s", &CancelToken::new()).await.err().unwrap();
        assert!(err.message.contains("circuit breaker"), "{}", err.message);
        assert!(err.message.contains("boom"));
        assert!(r.status("s").breaker_open_secs.is_some());
        // Cancellations and overflow do not count.
        let r2 = reg();
        for _ in 0..10 {
            let t = r2.begin("c", &CancelToken::new()).await.unwrap();
            t.finish(&Outcome::Failed(ErrKind::Cancelled, "c".into()));
        }
        assert!(r2.begin("c", &CancelToken::new()).await.is_ok());
    }

    #[test]
    fn breaker_unit_half_open_and_success() {
        let mut b = Breaker::default();
        let now = Instant::now();
        for _ in 0..BREAKER_THRESHOLD - 1 {
            assert!(!b.failure(now));
        }
        assert!(b.failure(now));
        assert!(b.check(now).is_err());
        let later = now + BREAKER_COOLDOWN + Duration::from_secs(1);
        assert!(b.check(later).is_ok());
        assert!(b.failure(later), "half-open: one failure re-trips");
        b.success();
        assert!(b.check(later).is_ok());
        assert_eq!(b.failures(), 0);
    }

    #[test]
    fn normalize_repairs_and_merges() {
        let tu = Block::ToolUse {
            id: "1".into(),
            name: "t".into(),
            input: json!({}),
        };
        let mut m = vec![
            Message::user_text("a"),
            Message {
                role: Role::Assistant,
                content: vec![tu],
            },
            // crashed: no result, and a new user message follows
            Message::user_text("b"),
            Message::user_text("c"),
        ];
        let n = normalize_history(&mut m);
        assert!(n >= 2);
        assert_eq!(m.len(), 3);
        assert!(
            matches!(&m[2].content[0], Block::ToolResult { tool_use_id, .. } if tool_use_id == "1")
        );
        assert_eq!(m[2].content.len(), 3);
        for w in m.windows(2) {
            assert_ne!(w[0].role, w[1].role);
        }
        assert_eq!(normalize_history(&mut m), 0);
    }

    #[test]
    fn shrink_preserves_image_blocks() {
        let img = crate::computer_use::encode_image("png", &[7u8; 5000]);
        let mut m = vec![Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "1".into(),
                content: format!("{}\n{img}", "x".repeat(5000)),
                is_error: false,
            }],
        }];
        assert_eq!(shrink_tool_results(&mut m, 500), 1);
        let Block::ToolResult { content, .. } = &m[0].content[0] else {
            panic!()
        };
        let (text, imgs) = crate::computer_use::split_images(content);
        assert!(text.contains("truncated"));
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].1.len(), img.len() - "\u{1f}IMG:png:\u{1f}".len());
        // image-only results are untouched
        let mut m2 = vec![Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "1".into(),
                content: img.clone(),
                is_error: false,
            }],
        }];
        assert_eq!(shrink_tool_results(&mut m2, 500), 0);
    }

    #[test]
    fn shrink_and_markers() {
        let mut m = vec![Message {
            role: Role::User,
            content: vec![
                Block::ToolResult {
                    tool_use_id: "1".into(),
                    content: "x".repeat(10_000),
                    is_error: false,
                },
                Block::ToolResult {
                    tool_use_id: "2".into(),
                    content: "short".into(),
                    is_error: false,
                },
            ],
        }];
        assert_eq!(shrink_tool_results(&mut m, 500), 1);
        let Block::ToolResult { content, .. } = &m[0].content[0] else {
            panic!()
        };
        assert!(content.chars().count() < 700 && content.contains("truncated"));
        assert!(last_turn_interrupted(&[Message::assistant_text(
            interruption_note(ErrKind::Cancelled, "")
        )]));
        assert!(last_turn_interrupted(&[Message::assistant_text(
            interruption_note(ErrKind::Other, "boom")
        )]));
        assert!(!last_turn_interrupted(&[Message::assistant_text("fine")]));
    }
}
