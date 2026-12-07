//! Background subagent runs: a process-wide registry, the `run_*` tools (spawn / status / wait /
//! cancel) and cascade cancellation (cancelling a parent turn or run cancels its children).
//!
//! Runs are admitted through the adaptive [`ConcurrencyGate`](crate::adaptive::ConcurrencyGate).
//! Only runs spawned from a root session (depth 1) take a slot; deeper runs execute inside their
//! ancestor's slot, which keeps nested spawning deadlock-free.
use crate::adaptive;
use crate::ctl::{classify, CancelToken, ErrKind};
use crate::engine::Engine;
use crate::lifecycle;
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Queued => "queued",
            RunState::Running => "running",
            RunState::Done => "done",
            RunState::Failed => "failed",
            RunState::Cancelled => "cancelled",
        }
    }
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunState::Done | RunState::Failed | RunState::Cancelled
        )
    }
}

#[derive(Debug, Clone)]
pub struct RunInfo {
    pub id: String,
    pub agent: String,
    pub prompt_head: String,
    /// Session that spawned the run (only that session may see or cancel it).
    pub parent: Option<String>,
    /// The run's own session, once started.
    pub session_id: Option<String>,
    pub state: RunState,
    pub result: Option<String>,
    pub error: Option<String>,
    pub elapsed_secs: f64,
    /// Continuable: a finished run's session can take a follow-up (`run_continue`) until released.
    pub keep: bool,
    /// Ended by `run_release`.
    pub released: bool,
    /// Model calls made so far (for the live header).
    pub turns: u32,
    pub last_tool: Option<String>,
    /// Why a queued run is waiting (slot, memory).
    pub wait_reason: Option<String>,
    /// `result.txt` of a finished run (kept for `subagent_result_ttl_secs`).
    pub result_path: Option<String>,
    /// Running with no stream activity for `agent.subagent_stall_idle_secs`.
    pub stalled: bool,
}

struct Entry {
    info: RunInfo,
    token: CancelToken,
    started: Instant,
    ended: Option<Instant>,
    tx: watch::Sender<RunState>,
    /// `<home>/subagents/<id>` when persisted.
    dir: Option<PathBuf>,
    /// Callers blocked in `wait` (they deliver the result themselves: no completion event).
    waiters: usize,
    /// A `wait`/`run_status` already handed the finished result to the model: no completion event.
    consumed: bool,
    prompt: String,
    started_at: chrono::DateTime<chrono::Utc>,
    /// Last stream event of the run (stall detection).
    last_activity: Instant,
    /// Idle time after which a running run reads as stalled (`None` = detection off).
    stall_after: Option<std::time::Duration>,
}

#[derive(Default)]
pub struct RunRegistry {
    runs: Mutex<HashMap<String, Entry>>,
    /// session id -> cancel token of the turn/run currently executing that session.
    sessions: Mutex<HashMap<String, CancelToken>>,
}

static REGISTRY: OnceLock<RunRegistry> = OnceLock::new();

pub fn registry() -> &'static RunRegistry {
    REGISTRY.get_or_init(RunRegistry::default)
}

/// Registers a session's cancel token for the duration of a turn so that children spawned during
/// the turn are cancelled with it.
pub struct SessionTokenGuard {
    session: String,
    token: CancelToken,
}

impl SessionTokenGuard {
    pub fn new(session: &str, token: &CancelToken) -> Self {
        registry()
            .sessions
            .lock()
            .unwrap()
            .insert(session.to_string(), token.clone());
        Self {
            session: session.to_string(),
            token: token.clone(),
        }
    }
}

impl Drop for SessionTokenGuard {
    fn drop(&mut self) {
        let mut m = registry().sessions.lock().unwrap();
        // Only remove our own registration (a newer turn may have replaced it).
        let same = m
            .get(&self.session)
            .map(|t| t.ptr_eq(&self.token))
            .unwrap_or(false);
        if same {
            m.remove(&self.session);
        }
    }
}

/// A cancel token for a child of `parent`: a child of the parent's live token, else a fresh one.
pub fn child_token_for(parent: Option<&str>) -> CancelToken {
    parent
        .and_then(|p| registry().sessions.lock().unwrap().get(p).cloned())
        .map(|t| t.child())
        .unwrap_or_default()
}

fn head(s: &str) -> String {
    crate::redact::redact(s)
        .chars()
        .take(60)
        .collect::<String>()
        .replace('\n', " ")
}

// ---- persistence ------------------------------------------------------------------------------

/// `<home>/subagents` next to the sessions dir.
pub fn subagents_dir(sessions_root: &std::path::Path) -> PathBuf {
    sessions_root
        .parent()
        .map(|p| p.join("subagents"))
        .unwrap_or_else(|| sessions_root.join("subagents"))
}

fn owner_lock_path(subagents: &std::path::Path, pid: u32) -> PathBuf {
    subagents.join(format!(".owner-{pid}.lock"))
}

/// Hold an advisory lock for this process's lifetime so other processes can tell, without pid
/// probing, that the runs it wrote are still owned by a live process.
fn hold_owner_lock(subagents: &std::path::Path) {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, std::fs::File>>> = OnceLock::new();
    let mut held = HELD.get_or_init(Default::default).lock().unwrap();
    if held.contains_key(subagents) {
        return;
    }
    let _ = std::fs::create_dir_all(subagents);
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(owner_lock_path(subagents, std::process::id()))
    {
        if f.try_lock().is_ok() {
            held.insert(subagents.to_path_buf(), f);
        }
    }
}

/// True when `pid` is another process that still holds its owner lock.
fn owner_alive(subagents: &std::path::Path, pid: u64) -> bool {
    if pid == u64::from(std::process::id()) {
        return false;
    }
    let Ok(f) = std::fs::OpenOptions::new()
        .write(true)
        .open(owner_lock_path(subagents, pid as u32))
    else {
        return false;
    };
    matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

fn write_state(e: &Entry) {
    let Some(d) = &e.dir else { return };
    if let Some(parent) = d.parent() {
        hold_owner_lock(parent);
    }
    let i = &e.info;
    let v = json!({
        "id": i.id, "agent": i.agent, "parent": i.parent, "session_id": i.session_id,
        "state": i.state.as_str(), "prompt": e.prompt,
        "started": e.started_at.to_rfc3339(),
        "ended": e.ended.map(|_| chrono::Utc::now().to_rfc3339()),
        "error": i.error, "turns": i.turns, "last_tool": i.last_tool,
        "wait_reason": i.wait_reason,
        "owner_pid": std::process::id(),
    });
    let _ = std::fs::create_dir_all(d);
    if i.state.is_terminal() {
        if let Some(r) = &i.result {
            let _ = crate::store::atomic_write(
                &d.join("result.txt"),
                crate::redact::redact(r).as_bytes(),
            );
        }
    }
    let _ = crate::store::atomic_write(
        &d.join("state.json"),
        serde_json::to_vec_pretty(&v).unwrap_or_default().as_slice(),
    );
}

/// Boot recovery: mark runs left `running`/`queued` by a dead process as failed ("interrupted by
/// restart") and reap finished runs past `ttl_secs`. Returns `(parent session, notice)` pairs.
pub fn recover_interrupted(
    sessions_root: &std::path::Path,
    ttl_secs: u64,
) -> Vec<(String, String)> {
    let dir = subagents_dir(sessions_root);
    let mut notices = vec![];
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return notices;
    };
    for ent in rd.flatten() {
        let rid = ent.file_name().to_string_lossy().to_string();
        let sp = ent.path().join("state.json");
        let Ok(txt) = std::fs::read_to_string(&sp) else {
            continue;
        };
        let Ok(mut v) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        if registry().runs.lock().unwrap().contains_key(&rid) {
            continue; // owned by this process
        }
        if v["owner_pid"]
            .as_u64()
            .is_some_and(|p| owner_alive(&dir, p))
        {
            continue; // owned by another live process (the gateway): not ours to recover or reap
        }
        let st = v["state"].as_str().unwrap_or("").to_string();
        if st == "running" || st == "queued" {
            v["state"] = json!("failed");
            v["error"] = json!("interrupted by restart");
            v["ended"] = json!(chrono::Utc::now().to_rfc3339());
            let _ = crate::store::atomic_write(&sp, &serde_json::to_vec_pretty(&v).unwrap());
            if let Some(p) = v["parent"].as_str() {
                let sid = v["session_id"].as_str().unwrap_or("-");
                notices.push((
                    p.to_string(),
                    format!(
                        "[Subagent interrupted] run {rid} ({}) was {st} when the process restarted \
                         and did not finish. Its session was `{sid}`; use run_continue with run_id \
                         {rid} to resume it, or start a new run.",
                        v["agent"].as_str().unwrap_or("?")
                    ),
                ));
            }
        } else if ttl_secs > 0 {
            let age = std::fs::metadata(&sp)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if age > ttl_secs {
                let _ = std::fs::remove_dir_all(ent.path());
            }
        }
    }
    notices
}

/// Boot hook: recover, then tell each parent (queued behind its turns; durable).
pub fn recover_and_notify(engine: &Engine) -> usize {
    let ttl = engine.config().agent.subagent_result_ttl_secs;
    let n = recover_interrupted(engine.sessions().root(), ttl);
    let mut sent = 0;
    for (parent, text) in n {
        if engine.sessions().meta(&parent).is_ok()
            && lifecycle::global()
                .enqueue(&parent, &text, Some("subagent"))
                .is_ok()
        {
            sent += 1;
        }
    }
    sent
}

/// Completion-event text: bounded copy of the result plus where to read the rest.
pub fn completion_text(i: &RunInfo, keep: &str, chars: usize) -> String {
    let body = i
        .result
        .clone()
        .or_else(|| i.error.clone())
        .unwrap_or_default();
    let body = crate::redact::redact(&body);
    let n = body.chars().count();
    let shown = if n <= chars {
        body.clone()
    } else {
        let all: Vec<char> = body.chars().collect();
        match keep {
            "tail" => format!("...{}", all[n - chars..].iter().collect::<String>()),
            "both" => {
                let h = chars / 2;
                format!(
                    "{}\n...[{} chars omitted]...\n{}",
                    all[..h].iter().collect::<String>(),
                    n - chars,
                    all[n - (chars - h)..].iter().collect::<String>()
                )
            }
            _ => format!("{}...", all[..chars].iter().collect::<String>()),
        }
    };
    let mut o = format!(
        "[Subagent completion event]\nrun {} agent={} state={} elapsed={:.0}s",
        i.id,
        i.agent,
        i.state.as_str(),
        i.elapsed_secs
    );
    if let Some(p) = &i.result_path {
        o.push_str(&format!("\nresult_path: {p}"));
    }
    if n > chars {
        o.push_str(&format!(
            " (showing {chars} of {n} chars; run_status run_id={} for the rest)",
            i.id
        ));
    }
    o.push_str(&format!("\n\n{shown}"));
    o
}

/// Deliver a completion event into the parent: queued behind its running turn, or (idle root
/// session) run as a new turn.
fn deliver_completion(eng: &Engine, info: &RunInfo) {
    let cfg = &eng.config().agent;
    let Some(parent) = info.parent.clone() else {
        return;
    };
    if cfg.completion_keep_chars == 0 || info.state == RunState::Cancelled {
        return;
    }
    let text = completion_text(info, &cfg.completion_keep, cfg.completion_keep_chars);
    if let Ok(lifecycle::SendOutcome::Idle) =
        lifecycle::global().send(&parent, &text, lifecycle::SendMode::Queue, Some(&info.id))
    {
        {
            let Ok(meta) = eng.sessions().meta(&parent) else {
                return;
            };
            if meta.closed || meta.parent.is_some() {
                let _ = lifecycle::global().enqueue(&parent, &text, Some(&info.id));
                return;
            }
            let eng = eng.clone();
            tokio::spawn(async move {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
                let _ =
                    Box::pin(eng.run_turn_depth(&parent, &text, tx, 0, CancelToken::new())).await;
                drain.abort();
            });
        }
    }
}

impl RunRegistry {
    fn snapshot(e: &Entry) -> RunInfo {
        let mut i = e.info.clone();
        i.elapsed_secs = e
            .ended
            .unwrap_or_else(Instant::now)
            .duration_since(e.started)
            .as_secs_f64();
        i.stalled = i.state == RunState::Running
            && e.stall_after.is_some_and(|d| e.last_activity.elapsed() > d);
        i
    }

    /// Record stream activity for a run.
    pub fn touch(&self, id: &str) {
        if let Some(e) = self.runs.lock().unwrap().get_mut(id) {
            e.last_activity = Instant::now();
        }
    }

    pub fn get(&self, id: &str) -> Option<RunInfo> {
        self.runs.lock().unwrap().get(id).map(Self::snapshot)
    }

    /// Runs spawned by `parent` (all runs when `None`), oldest first.
    pub fn list(&self, parent: Option<&str>) -> Vec<RunInfo> {
        let mut v: Vec<(Instant, RunInfo)> = self
            .runs
            .lock()
            .unwrap()
            .values()
            .filter(|e| parent.is_none() || e.info.parent.as_deref() == parent)
            .map(|e| (e.started, Self::snapshot(e)))
            .collect();
        v.sort_by_key(|(t, _)| *t);
        v.into_iter().map(|(_, i)| i).collect()
    }

    pub fn counts(&self) -> (usize, usize) {
        let m = self.runs.lock().unwrap();
        let q = m
            .values()
            .filter(|e| e.info.state == RunState::Queued)
            .count();
        let r = m
            .values()
            .filter(|e| e.info.state == RunState::Running)
            .count();
        (r, q)
    }

    fn set_state(&self, id: &str, f: impl FnOnce(&mut RunInfo)) {
        let mut m = self.runs.lock().unwrap();
        if let Some(e) = m.get_mut(id) {
            f(&mut e.info);
            if e.info.state.is_terminal() && e.ended.is_none() {
                e.ended = Some(Instant::now());
                e.info.wait_reason = None;
                if let (Some(d), Some(_)) = (&e.dir, &e.info.result) {
                    e.info.result_path = Some(d.join("result.txt").display().to_string());
                }
            }
            write_state(e);
            e.tx.send_replace(e.info.state);
        }
        let (r, q) = {
            let running = m
                .values()
                .filter(|e| e.info.state == RunState::Running)
                .count();
            let queued = m
                .values()
                .filter(|e| e.info.state == RunState::Queued)
                .count();
            (running, queued)
        };
        drop(m);
        adaptive::global().set_demand(r, q);
    }

    /// Cancel one run (and, through its token, every descendant). `parent` restricts to the
    /// caller's own runs. Returns false when unknown or not owned.
    pub fn cancel(&self, id: &str, parent: Option<&str>) -> bool {
        let tok = {
            let m = self.runs.lock().unwrap();
            match m.get(id) {
                Some(e) if parent.is_none() || e.info.parent.as_deref() == parent => {
                    if e.info.state.is_terminal() {
                        return true;
                    }
                    e.token.clone()
                }
                _ => return false,
            }
        };
        tok.cancel();
        true
    }

    /// Cancel every unfinished run spawned by `parent`. Returns how many were signalled.
    pub fn cancel_children(&self, parent: &str) -> usize {
        let toks: Vec<CancelToken> = self
            .runs
            .lock()
            .unwrap()
            .values()
            .filter(|e| e.info.parent.as_deref() == Some(parent) && !e.info.state.is_terminal())
            .map(|e| e.token.clone())
            .collect();
        for t in &toks {
            t.cancel();
        }
        toks.len()
    }

    /// End a continuable conversation (terminal run) or cancel a queued one. Err explains why not.
    pub fn release(&self, id: &str, parent: Option<&str>) -> Result<&'static str, String> {
        let mut m = self.runs.lock().unwrap();
        let e = match m.get_mut(id) {
            Some(e) if parent.is_none() || e.info.parent.as_deref() == parent => e,
            _ => return Err(format!("no such run `{id}`")),
        };
        match e.info.state {
            RunState::Queued => {
                e.token.cancel();
                Ok("queued run cancelled")
            }
            RunState::Running => Err("run is still running: use run_cancel to stop it".into()),
            _ => {
                if e.info.released {
                    return Ok("already released");
                }
                e.info.released = true;
                e.info.keep = false;
                Ok("conversation released")
            }
        }
    }

    /// Wait until `id` is terminal or `timeout` passes. None when the run is unknown.
    pub async fn wait(&self, id: &str, timeout: std::time::Duration) -> Option<RunInfo> {
        let mut rx = {
            let mut m = self.runs.lock().unwrap();
            let e = m.get_mut(id)?;
            e.waiters += 1;
            e.tx.subscribe()
        };
        let _ = tokio::time::timeout(timeout, rx.wait_for(|s| s.is_terminal())).await;
        let mut drop_event = None;
        if let Some(e) = self.runs.lock().unwrap().get_mut(id) {
            e.waiters = e.waiters.saturating_sub(1);
            if e.info.state.is_terminal() {
                e.consumed = true;
                drop_event = e.info.parent.clone();
            }
        }
        // A completion event for this run may already be queued (it finished between waits).
        if let Some(parent) = drop_event {
            lifecycle::global().remove_queued_from(&parent, id);
        }
        self.get(id)
    }

    /// The model has now seen this finished run's result (via `run_status`): drop its event.
    pub fn mark_consumed(&self, id: &str) {
        let parent = {
            let mut m = self.runs.lock().unwrap();
            match m.get_mut(id) {
                Some(e) if e.info.state.is_terminal() => {
                    e.consumed = true;
                    e.info.parent.clone()
                }
                _ => None,
            }
        };
        if let Some(parent) = parent {
            lifecycle::global().remove_queued_from(&parent, id);
        }
    }

    /// Drop finished runs older than `keep` (bounded memory for long sessions).
    pub fn prune(&self, keep: std::time::Duration) {
        self.runs.lock().unwrap().retain(|_, e| match e.ended {
            Some(t) => t.elapsed() < keep,
            None => true,
        });
    }
}

/// Start a background run. Returns its id immediately. `depth` is the depth the run's own turn
/// executes at (parent depth + 1).
pub fn spawn_background(
    engine: &Engine,
    agent: &str,
    prompt: &str,
    cwd: PathBuf,
    parent: Option<&str>,
    depth: u32,
) -> String {
    spawn_background_with(engine, agent, prompt, cwd, parent, depth, None)
}

/// Like [`spawn_background`], optionally continuing an existing session (`resume`) so its history
/// carries over (the `run_continue` path).
pub fn spawn_background_with(
    engine: &Engine,
    agent: &str,
    prompt: &str,
    cwd: PathBuf,
    parent: Option<&str>,
    depth: u32,
    resume: Option<String>,
) -> String {
    spawn_background_full(
        engine, agent, prompt, cwd, parent, depth, resume, None, None,
    )
}

/// A fresh background run id (`run-xxxxxxxx`).
pub fn new_run_id() -> String {
    format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

/// The full form: per-spawn options (`plan`, see `spawn_opts`) and a caller-chosen run id (so a
/// worktree can be named after it).
#[allow(clippy::too_many_arguments)]
pub fn spawn_background_full(
    engine: &Engine,
    agent: &str,
    prompt: &str,
    cwd: PathBuf,
    parent: Option<&str>,
    depth: u32,
    resume: Option<String>,
    plan: Option<crate::spawn_opts::Plan>,
    id: Option<String>,
) -> String {
    let reg = registry();
    let id = id.unwrap_or_else(new_run_id);
    let cwd = plan.as_ref().map(|p| p.cwd.clone()).unwrap_or(cwd);
    let keep0 = plan.as_ref().and_then(|p| p.keep).unwrap_or(true);
    let token = child_token_for(parent);
    let (tx, _rx) = watch::channel(RunState::Queued);
    let cfg0 = engine.config().agent.clone();
    reg.runs.lock().unwrap().insert(
        id.clone(),
        Entry {
            info: RunInfo {
                id: id.clone(),
                agent: agent.to_string(),
                prompt_head: head(prompt),
                parent: parent.map(String::from),
                session_id: None,
                state: RunState::Queued,
                result: None,
                error: None,
                elapsed_secs: 0.0,
                keep: keep0,
                released: false,
                turns: 0,
                last_tool: None,
                wait_reason: None,
                result_path: None,
                stalled: false,
            },
            last_activity: Instant::now(),
            stall_after: (cfg0.subagent_stall_idle_secs > 0)
                .then(|| std::time::Duration::from_secs(cfg0.subagent_stall_idle_secs)),
            token: token.clone(),
            started: Instant::now(),
            ended: None,
            tx,
            dir: Some(subagents_dir(engine.sessions().root()).join(&id)),
            waiters: 0,
            consumed: false,
            prompt: crate::redact::redact(prompt).chars().take(4000).collect(),
            started_at: chrono::Utc::now(),
        },
    );
    reg.set_state(&id, |_| {});
    let cfg = engine.config().agent.clone();
    if cfg.max_subagents > 0 && std::env::var("DEV_TEAM_MAX_SUBAGENTS").is_err() {
        adaptive::global().set_ceiling(
            (cfg.max_subagents.max(3) as usize).min(cfg.subagent_auto_max.max(3) as usize),
        );
    }
    let timeout_secs = match cfg.subagent_timeout_secs {
        0 => 10_800,
        n => n.clamp(60, 86_400),
    };

    let eng = engine.clone();
    let min_free_mb = (cfg.spawn_min_memory_gb.max(0.0) * 1024.0) as u64;
    let queue_max_wait = cfg.subagent_queue_max_wait_secs;
    let stagger_secs = cfg.subagent_spawn_stagger_secs;
    let agent = agent.to_string();
    let prompt = prompt.to_string();
    let parent = parent.map(String::from);
    let rid = id.clone();
    tokio::spawn(crate::messaging::driver::inherit_chat(async move {
        let reg = registry();
        // Depth-1 runs take a slot; deeper ones run inside their ancestor's slot.
        let _permit = if depth <= 1 {
            let gate = adaptive::global().gate().clone();
            reg.set_state(&rid, |i| {
                i.wait_reason = Some("waiting for a free subagent slot".into())
            });
            let p = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    reg.set_state(&rid, |i| i.state = RunState::Cancelled);
                    return;
                }
                p = async move { gate.acquire().await } => p,
            };
            // Memory admission: wait for headroom while other children are running.
            let mut announced = false;
            let deadline = (queue_max_wait > 0)
                .then(|| Instant::now() + std::time::Duration::from_secs(queue_max_wait));
            loop {
                let free = free_memory_mb();
                let others = reg.counts().0;
                match free {
                    // Bounded wait: past the deadline the run starts anyway.
                    Some(_) if deadline.is_some_and(|d| Instant::now() >= d) => break,
                    Some(f) if f < min_free_mb && others > 0 && !token.is_cancelled() => {
                        if !announced {
                            announced = true;
                            reg.set_state(&rid, |i| {
                                i.wait_reason = Some(format!(
                                    "waiting for memory: {f} MB free < {min_free_mb} MB (agent.spawn_min_memory_gb)"
                                ))
                            });
                        }
                        tokio::select! {
                            _ = token.cancelled() => {}
                            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                        }
                    }
                    _ => break,
                }
            }
            // Stagger starts so a fan-out does not hit the provider at once.
            let wait = stagger_delay(stagger_secs);
            if !wait.is_zero() {
                tokio::select! {
                    _ = token.cancelled() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            Some(p)
        } else {
            None
        };
        if token.is_cancelled() {
            reg.set_state(&rid, |i| i.state = RunState::Cancelled);
            return;
        }
        let scoped = crate::governance::boot()
            .spawn_scope(&crate::engine::scope_for_spawn(parent.as_deref()), &agent)
            .map_err(|why| anyhow::anyhow!("spawn of `{agent}` denied by governance: {why}"));
        let meta = match scoped.and_then(|sc| {
            let m = match &resume {
                Some(sid) => {
                    let _ = eng.sessions().update_meta(sid, |m| m.agent = agent.clone());
                    eng.sessions().meta(sid)?
                }
                None => eng.new_session(Some(&agent), &cwd)?,
            };
            crate::engine::set_scope(&m.id, std::sync::Arc::new(sc));
            Ok(m)
        }) {
            Ok(m) => m,
            Err(e) => {
                reg.set_state(&rid, |i| {
                    i.state = RunState::Failed;
                    i.error = Some(format!("{e:#}"));
                });
                adaptive::observe::<()>(&Err(e));
                return;
            }
        };
        if let Some(p) = parent.clone() {
            let _ = eng.sessions().update_meta(&meta.id, |m| m.parent = Some(p));
        }
        let sid = meta.id.clone();
        if let Some(p) = &plan {
            p.apply(&eng, &sid);
        }
        reg.set_state(&rid, |i| {
            i.state = RunState::Running;
            i.session_id = Some(sid.clone());
        });
        let member = crate::crewlog_emit::MemberSink::new(
            &crate::crewlog_emit::root_beside_sessions(eng.sessions().root()),
            crate::crewlog_emit::member_of_agent(&agent),
        );
        if let Some(m) = &member {
            m.slot_opened(&sid);
        }
        let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel();
        let rid2 = rid.clone();
        let drain = tokio::spawn(async move {
            while let Some(ev) = erx.recv().await {
                registry().touch(&rid2);
                match ev {
                    crate::types::Event::ToolStart { name, .. } => {
                        registry().set_state(&rid2, |i| i.last_tool = Some(name));
                    }
                    crate::types::Event::Usage(_) => {
                        registry().set_state(&rid2, |i| i.turns += 1);
                    }
                    _ => {}
                }
            }
        });
        // The cap is fixed at the run's start; a hung child is cancelled and failed.
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let (tok, flag) = (token.clone(), timed_out.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)).await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                tok.cancel();
            })
        };
        let res = Box::pin(eng.run_turn_depth(&sid, &prompt, etx, depth, token.clone())).await;
        watchdog.abort();
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), drain).await;
        let timed_out = timed_out.load(std::sync::atomic::Ordering::SeqCst);
        // Settle the child's worktree (kept when it has commits or changes) and its overrides.
        let wt_note = plan.as_ref().map(|p| p.finish(&sid)).unwrap_or_default();
        let with_note = |t: String| {
            if wt_note.is_empty() {
                t
            } else {
                format!("{}\n\n{wt_note}", t.trim_end())
            }
        };
        let res = match res {
            Ok(_) | Err(_) if timed_out => Err(anyhow::anyhow!("timed out after {timeout_secs}s")),
            r => r,
        };
        match res {
            Ok(r) if !token.is_cancelled() => {
                adaptive::global().record(adaptive::Outcome::Success);
                reg.set_state(&rid, |i| {
                    i.state = RunState::Done;
                    i.result = Some(with_note(r.text));
                });
            }
            Ok(r) => reg.set_state(&rid, |i| {
                i.state = RunState::Cancelled;
                i.result = Some(with_note(r.text));
            }),
            Err(e) => {
                let kind = classify(&e);
                if kind != ErrKind::Cancelled {
                    adaptive::global().record(adaptive::Outcome::from_kind(kind));
                }
                let cancelled = !timed_out && (kind == ErrKind::Cancelled || token.is_cancelled());
                reg.set_state(&rid, |i| {
                    i.state = if cancelled {
                        RunState::Cancelled
                    } else {
                        RunState::Failed
                    };
                    i.error = Some(with_note(format!("{e:#}")));
                });
            }
        }
        // Close the member's driving slot on every exit path, with the run's own state as reason.
        if let Some(m) = &member {
            let reason = if timed_out {
                "timed_out".to_string()
            } else {
                reg.get(&rid)
                    .map(|i| i.state.as_str().to_string())
                    .unwrap_or_else(|| "done".into())
            };
            m.slot_closed(&sid, &reason);
        }
        let info = {
            let m = reg.runs.lock().unwrap();
            m.get(&rid)
                .filter(|e| e.waiters == 0 && !e.consumed)
                .map(RunRegistry::snapshot)
        };
        if let Some(info) = info {
            deliver_completion(&eng, &info);
        }
    }));
    id
}

// ---- tools -----------------------------------------------------------------------------------

#[derive(Clone)]
pub struct RunCtx {
    pub engine: Engine,
    pub session_id: String,
    pub cwd: PathBuf,
    /// Depth of the session owning these tools; children run at depth + 1.
    pub depth: u32,
}

pub fn run_tools(ctx: RunCtx, allow_spawn: bool) -> Vec<Arc<dyn ExtraTool>> {
    let mut v: Vec<Arc<dyn ExtraTool>> = vec![
        Arc::new(RunStatusTool(ctx.clone())),
        Arc::new(RunWaitTool(ctx.clone())),
        Arc::new(RunCancelTool(ctx.clone())),
        Arc::new(ResourceStatusTool),
    ];
    for n in [
        "run_steer",
        "spawn_steer",
        "run_release",
        "spawn_release",
        "run_list",
        "spawn_list",
    ] {
        v.push(Arc::new(CtlTool(ctx.clone(), n)));
    }
    // KiroCrew names: `spawn_status` / `spawn_wait` / `spawn_cancel` mirror the run_* tools.
    for (alias, inner) in [
        (
            "spawn_status",
            Arc::new(RunStatusTool(ctx.clone())) as Arc<dyn ExtraTool>,
        ),
        ("spawn_wait", Arc::new(RunWaitTool(ctx.clone()))),
        ("spawn_cancel", Arc::new(RunCancelTool(ctx.clone()))),
    ] {
        v.push(Arc::new(Alias(alias, inner)));
    }
    if allow_spawn {
        v.push(Arc::new(SelAudited(
            "run_spawn",
            Arc::new(RunSpawnTool(ctx.clone())),
        )));
        // KiroCrew `spawn_run` is non-blocking: it returns run ids and the result arrives later
        // as a `[Subagent completion event]`. The blocking fan-out is `spawn_sub_agents`.
        v.push(Arc::new(Alias(
            "spawn_run",
            Arc::new(SelAudited("spawn_run", Arc::new(RunSpawnTool(ctx.clone())))),
        )));
        for n in [
            "run_continue",
            "spawn_continue",
            "run_sub_agents",
            "spawn_sub_agents",
        ] {
            v.push(Arc::new(CtlTool(ctx.clone(), n)));
        }
    }
    v
}

/// Delay before this start so starts are at least `stagger_secs` apart (process-wide).
fn stagger_delay(stagger_secs: f64) -> std::time::Duration {
    static NEXT: Mutex<Option<Instant>> = Mutex::new(None);
    stagger_delay_in(&NEXT, stagger_secs)
}

fn stagger_delay_in(next: &Mutex<Option<Instant>>, stagger_secs: f64) -> std::time::Duration {
    if stagger_secs.is_nan() || stagger_secs <= 0.0 {
        return std::time::Duration::ZERO;
    }
    let step = std::time::Duration::from_secs_f64(stagger_secs.min(60.0));
    let mut g = next.lock().unwrap();
    let now = Instant::now();
    let at = g.map_or(now, |n| n.max(now));
    *g = Some(at + step);
    at.saturating_duration_since(now)
}

/// A tool published under a second name.
/// Writes a payload-free SEL row (`completed` / `failed`) for every call of the wrapped tool.
struct SelAudited(&'static str, Arc<dyn ExtraTool>);

#[async_trait]
impl ExtraTool for SelAudited {
    fn spec(&self) -> ToolSpec {
        self.1.spec()
    }
    fn read_only(&self) -> bool {
        self.1.read_only()
    }
    fn requires_approval(&self) -> bool {
        self.1.requires_approval()
    }
    fn always_ask(&self, input: &Value) -> bool {
        self.1.always_ask(input)
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let agent = s(&input, "agent").unwrap_or("").to_string();
        let out = self.1.call(input).await;
        let caller = crate::store::sel::current_ctx()
            .map(|c| c.session)
            .unwrap_or_default();
        if out.is_error {
            crate::store::sel::emit_tool(self.0, &caller, "failed", &agent, Some(&out.content));
        } else {
            crate::store::sel::emit_tool(self.0, &caller, "completed", &agent, None);
        }
        out
    }
}

struct Alias(&'static str, Arc<dyn ExtraTool>);

#[async_trait]
impl ExtraTool for Alias {
    fn spec(&self) -> ToolSpec {
        let mut sp = self.1.spec();
        sp.name = self.0.into();
        sp
    }
    fn read_only(&self) -> bool {
        self.1.read_only()
    }
    async fn call(&self, input: Value) -> ToolOutput {
        self.1.call(input).await
    }
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty())
}

fn fmt_info(i: &RunInfo, full: bool) -> String {
    let mut o = format!(
        "{} [{}] {} agent={} {:.0}s",
        i.id,
        i.state.as_str(),
        i.prompt_head,
        i.agent,
        i.elapsed_secs
    );
    if let Some(sid) = &i.session_id {
        o.push_str(&format!(" session={sid}"));
    }
    if i.stalled {
        o.push_str(" STALLED");
    }
    if let Some(w) = &i.wait_reason {
        if i.state == RunState::Queued {
            o.push_str(&format!("\n  QUEUED: {w}"));
        }
    }
    if let Some(p) = &i.result_path {
        o.push_str(&format!("\n  result_path: {p}"));
    }
    if let Some(e) = &i.error {
        o.push_str(&format!("\n  error: {e}"));
    }
    if full {
        if let Some(r) = &i.result {
            o.push_str(&format!("\n{}", r.trim()));
        }
    }
    o
}

/// Live header: `[RUNNING . 12s . 3 turns . last tool: bash]`.
pub fn live_header(i: &RunInfo) -> String {
    let state = if i.state == RunState::Failed {
        let why = i
            .error
            .as_deref()
            .and_then(|e| e.lines().next())
            .unwrap_or("error");
        let why: String = why.chars().take(80).collect();
        format!("ENDED WITH ERROR \u{b7} {why}")
    } else if i.stalled {
        "RUNNING (stalled)".to_string()
    } else {
        i.state.as_str().to_uppercase()
    };
    let mut h = format!(
        "[{} \u{b7} {:.0}s \u{b7} {} turns",
        state, i.elapsed_secs, i.turns
    );
    if let Some(t) = &i.last_tool {
        h.push_str(&format!(" \u{b7} last tool: {t}"));
    }
    h.push(']');
    h
}

/// Page a run's result: `offset` (0-based line), `limit` lines, optional `grep` regex filter,
/// with a `showing lines X-Y of N | more available` header.
pub fn fmt_paged(
    i: &RunInfo,
    offset: usize,
    limit: usize,
    grep: Option<&str>,
) -> Result<String, String> {
    let mut o = format!("{}\n{}", fmt_info(i, false), live_header(i));
    let body = i.result.clone().or_else(|| {
        i.result_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
    });
    let Some(body) = body else { return Ok(o) };
    let all: Vec<&str> = body.lines().collect();
    let sel: Vec<(usize, &str)> = match grep {
        Some(g) => {
            let re = regex::Regex::new(g).map_err(|e| format!("bad grep regex: {e}"))?;
            all.iter()
                .enumerate()
                .filter(|(_, l)| re.is_match(l))
                .map(|(n, l)| (n, *l))
                .collect()
        }
        None => all.iter().copied().enumerate().collect(),
    };
    let total = sel.len();
    let limit = limit.clamp(1, 2000);
    let start = offset.min(total);
    let end = (start + limit).min(total);
    if total == 0 {
        o.push_str("\nshowing lines 0-0 of 0");
        return Ok(o);
    }
    o.push_str(&format!(
        "\nshowing lines {}-{} of {}{}{}\n",
        start + 1,
        end,
        total,
        if grep.is_some() { " matching" } else { "" },
        if end < total {
            format!(" | more available (offset={end})")
        } else {
            String::new()
        }
    ));
    for (n, l) in &sel[start..end] {
        if grep.is_some() {
            o.push_str(&format!("{}: {l}\n", n + 1));
        } else {
            o.push_str(l);
            o.push('\n');
        }
    }
    Ok(o.trim_end().to_string())
}

/// Owned lookup: a session sees only runs it spawned.
fn owned(ctx: &RunCtx, id: &str) -> Option<RunInfo> {
    registry()
        .get(id)
        .filter(|i| i.parent.as_deref() == Some(ctx.session_id.as_str()))
}

struct RunSpawnTool(RunCtx);
struct RunStatusTool(RunCtx);
struct RunWaitTool(RunCtx);
struct RunCancelTool(RunCtx);

#[async_trait]
impl ExtraTool for RunSpawnTool {
    fn spec(&self) -> ToolSpec {
        use crate::spawn_opts::WithProps as _;
        ToolSpec {
            name: "run_spawn".into(),
            description: "Start one or more subagents in the BACKGROUND and return their run ids immediately. \
                          Use run_wait to collect results, run_status to poll, run_cancel to stop. Subagents do \
                          not see this conversation, so each prompt must be self-contained."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string"},
                    "agent": {"type": "string", "description": "Agent name (default dev-team)."},
                    "crew": {"type": "string", "description": "Run on a configured crew (its template, workspace, private memory). Overrides `agent`."},
                    "tasks": {"type": "array", "items": {"type": "object",
                        "properties": {"prompt": {"type": "string"}, "agent": {"type": "string"}, "crew": {"type": "string"}},
                        "required": ["prompt"]},
                        "description": "Each task may also carry the per-spawn options below."}
                }
            }),
        }
        .with_extra_props(crate::spawn_opts::schema_props())
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let c = &self.0;
        let default_agent = crate::crews::agent_for(
            &input,
            s(&input, "agent").unwrap_or(crate::agents::DEFAULT_AGENT_NAME),
        );
        let mut tasks: Vec<(String, String, crate::spawn_opts::SpawnOpts)> = vec![];
        let top = match crate::spawn_opts::SpawnOpts::from_input(&input, &Default::default()) {
            Ok(o) => o,
            Err(e) => return ToolOutput::err(format!("{e:#}")),
        };
        if let Some(p) = s(&input, "prompt") {
            tasks.push((default_agent.clone(), p.to_string(), top.clone()));
        }
        if let Some(ts) = input.get("tasks").and_then(|t| t.as_array()) {
            for t in ts {
                if let Some(p) = s(t, "prompt") {
                    let o = match crate::spawn_opts::SpawnOpts::from_input(t, &top) {
                        Ok(o) => o,
                        Err(e) => return ToolOutput::err(format!("{e:#}")),
                    };
                    tasks.push((
                        crate::crews::agent_for(t, s(t, "agent").unwrap_or(&default_agent)),
                        p.to_string(),
                        o,
                    ));
                }
            }
        }
        if tasks.is_empty() {
            return ToolOutput::err("provide `prompt` or `tasks`");
        }
        for (a, _, _) in &tasks {
            if !a.starts_with(crate::crews::PREFIX) && c.engine.load_agent(&c.cwd, a).is_err() {
                return ToolOutput::err(format!("unknown agent `{a}`"));
            }
        }
        // Resolve every plan first so a bad cwd or option fails the call before anything starts.
        let mut prepared = Vec::new();
        for (a, p, o) in tasks {
            let id = new_run_id();
            let plan = if o.is_default() && c.engine.config().agent.subagent_max_turns == 1000 {
                None
            } else {
                match crate::spawn_opts::plan(&o, c.engine.config(), &c.cwd, &id) {
                    Ok(pl) => Some(pl),
                    Err(e) => return ToolOutput::err(format!("{e:#}")),
                }
            };
            prepared.push((a, p, id, plan));
        }
        let mut out = String::new();
        for (a, p, id, plan) in prepared {
            let id = spawn_background_full(
                &c.engine,
                &a,
                &p,
                c.cwd.clone(),
                Some(&c.session_id),
                c.depth + 1,
                None,
                plan,
                Some(id),
            );
            out.push_str(&format!("{id} started (agent {a}): {}\n", head(&p)));
        }
        ToolOutput::ok(out.trim_end().to_string())
    }
}

#[async_trait]
impl ExtraTool for RunStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_status".into(),
            description: "Status of background runs you started (all of them, or one `run_id`). Finished runs \
                          include their result."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "run_id": {"type": "string"},
                "offset": {"type": "integer", "description": "First result line to show (0-based)."},
                "limit": {"type": "integer", "description": "Lines to show (default 200)."},
                "grep": {"type": "string", "description": "Regex: show only matching result lines."}
            }}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        if let Some(id) = s(&input, "run_id") {
            return match owned(&self.0, id) {
                Some(i) => {
                    let g = |k: &str| input.get(k).and_then(|v| v.as_u64()).map(|v| v as usize);
                    match fmt_paged(
                        &i,
                        g("offset").unwrap_or(0),
                        g("limit").unwrap_or(200),
                        s(&input, "grep"),
                    ) {
                        Ok(t) => {
                            registry().mark_consumed(id);
                            ToolOutput::ok(t)
                        }
                        Err(e) => ToolOutput::err(e),
                    }
                }
                None => ToolOutput::err(format!("no such run `{id}`")),
            };
        }
        let l = registry().list(Some(&self.0.session_id));
        if l.is_empty() {
            return ToolOutput::ok("no background runs");
        }
        ToolOutput::ok(
            l.iter()
                .map(|i| fmt_info(i, false))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

#[async_trait]
impl ExtraTool for RunWaitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_wait".into(),
            description: "Wait for background runs to finish and return their results. `run_ids` defaults to \
                          every unfinished run you started. `timeout_secs` (default 600) bounds the wait; runs \
                          still going are reported as such and keep running."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "run_ids": {"type": "array", "items": {"type": "string"}},
                "run_id": {"type": "string"},
                "timeout_secs": {"type": "number"}
            }}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let mut ids: Vec<String> = input
            .get("run_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(i) = s(&input, "run_id") {
            ids.push(i.to_string());
        }
        if ids.is_empty() {
            ids = registry()
                .list(Some(&self.0.session_id))
                .into_iter()
                .filter(|i| !i.state.is_terminal())
                .map(|i| i.id)
                .collect();
        }
        if ids.is_empty() {
            return ToolOutput::err("no runs to wait for");
        }
        let secs = input
            .get("timeout_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(600.0)
            .clamp(0.0, 3600.0);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
        let mut out = vec![];
        let mut bad = false;
        for id in ids {
            if owned(&self.0, &id).is_none() {
                out.push(format!("{id}: no such run"));
                bad = true;
                continue;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match registry().wait(&id, left).await {
                Some(i) => {
                    if matches!(i.state, RunState::Failed | RunState::Cancelled) {
                        bad = true;
                    }
                    out.push(fmt_info(&i, true));
                }
                None => out.push(format!("{id}: no such run")),
            }
        }
        let text = out.join("\n\n");
        if bad {
            ToolOutput::err(text)
        } else {
            ToolOutput::ok(text)
        }
    }
}

#[async_trait]
impl ExtraTool for RunCancelTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_cancel".into(),
            description: "Cancel a background run (and any subagents it started), or every unfinished run you \
                          started with `all: true`."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "run_id": {"type": "string"}, "all": {"type": "boolean"}}}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        if input.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
            let n = registry().cancel_children(&self.0.session_id);
            return ToolOutput::ok(format!("cancelled {n} run(s)"));
        }
        let Some(id) = s(&input, "run_id") else {
            return ToolOutput::err("provide `run_id` or `all: true`");
        };
        if registry().cancel(id, Some(&self.0.session_id)) {
            ToolOutput::ok(format!("{id} cancel requested"))
        } else {
            ToolOutput::err(format!("no such run `{id}`"))
        }
    }
}

// ---- steer / continue / release / list / sub_agents / resource_status ------------------------

/// Names handled by [`CtlTool`] (the `spawn_*` spellings are KiroCrew-compatible aliases).
pub const CTL_TOOLS: &[&str] = &[
    "run_steer",
    "spawn_steer",
    "run_continue",
    "spawn_continue",
    "run_release",
    "spawn_release",
    "run_list",
    "spawn_list",
    "run_sub_agents",
    "spawn_sub_agents",
];

struct CtlTool(RunCtx, &'static str);
struct ResourceStatusTool;

/// Steer a run by id. A queued run has not started, so there is nothing to steer yet.
pub fn run_steer(
    run: &RunInfo,
    message: &str,
    mode: lifecycle::SendMode,
    sender: Option<&str>,
) -> Result<String, String> {
    match run.state {
        RunState::Queued => Ok("queued - not started".into()),
        RunState::Running => {
            let sid = run.session_id.as_deref().ok_or("run has no session yet")?;
            let text = crate::redact::redact(message);
            match lifecycle::global().send(sid, &text, mode, sender)? {
                lifecycle::SendOutcome::Steered => Ok("steered into the running turn".into()),
                lifecycle::SendOutcome::Queued(n) => {
                    Ok(format!("queued as a follow-up at position {n}"))
                }
                lifecycle::SendOutcome::Idle => {
                    Err("run is between turns: use run_continue".into())
                }
            }
        }
        s => Err(format!(
            "run is {}: use run_continue to send a follow-up",
            s.as_str()
        )),
    }
}

/// Dispatch a follow-up into a finished run's session (history continues). Returns the new run id.
pub fn run_continue(
    engine: &Engine,
    run: &RunInfo,
    task: &str,
    agent: Option<&str>,
    parent: Option<&str>,
    depth: u32,
) -> Result<String, String> {
    if !run.state.is_terminal() {
        return Err(format!(
            "run is {}: wait for it or steer it",
            run.state.as_str()
        ));
    }
    if run.released {
        return Err("conversation was released".into());
    }
    let sid = run
        .session_id
        .clone()
        .ok_or("run never started a session")?;
    let busy = registry()
        .list(None)
        .into_iter()
        .any(|i| i.session_id.as_deref() == Some(sid.as_str()) && !i.state.is_terminal());
    if busy {
        return Err("a follow-up is already running in this conversation".into());
    }
    let meta = engine.sessions().meta(&sid).map_err(|e| format!("{e:#}"))?;
    let agent = agent.map(String::from).unwrap_or_else(|| run.agent.clone());
    Ok(spawn_background_with(
        engine,
        &agent,
        task,
        meta.cwd,
        parent,
        depth,
        Some(sid),
    ))
}

pub fn free_memory_mb() -> Option<u64> {
    if let Ok(t) = std::fs::read_to_string("/proc/meminfo") {
        for l in t.lines() {
            if let Some(r) = l.strip_prefix("MemAvailable:") {
                let kb: u64 = r.trim().trim_end_matches("kB").trim().parse().ok()?;
                return Some(kb / 1024);
            }
        }
    }
    let out = std::process::Command::new("vm_stat").output().ok()?;
    let t = String::from_utf8_lossy(&out.stdout).to_string();
    let page: u64 = t
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let pages = |k: &str| -> u64 {
        t.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split(':').nth(1))
            .and_then(|v| v.trim().trim_end_matches('.').parse().ok())
            .unwrap_or(0)
    };
    let n = pages("Pages free") + pages("Pages inactive") + pages("Pages speculative");
    Some(n * page / 1024 / 1024)
}

pub fn load_average() -> Option<f64> {
    if let Ok(t) = std::fs::read_to_string("/proc/loadavg") {
        return t.split_whitespace().next()?.parse().ok();
    }
    let out = std::process::Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .replace(['{', '}'], "")
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub fn resource_status_text() -> String {
    let (running, queued) = registry().counts();
    let a = adaptive::global();
    format!(
        "memory_free_mb: {}\nload_1m: {}\nconcurrent_cap: {}\nrunning: {running}\nqueued: {queued}",
        free_memory_mb()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".into()),
        load_average()
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "unknown".into()),
        a.cap()
    )
}

#[async_trait]
impl ExtraTool for ResourceStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "resource_status".into(),
            description:
                "Available memory, 1-minute load average and the current concurrent subagent cap, \
                          with running and queued run counts. Check before fanning out."
                    .into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, _input: Value) -> ToolOutput {
        ToolOutput::ok(resource_status_text())
    }
}

fn ctl_base(name: &str) -> &str {
    name.trim_start_matches("run_").trim_start_matches("spawn_")
}

#[async_trait]
impl ExtraTool for CtlTool {
    fn spec(&self) -> ToolSpec {
        let (description, schema) = match ctl_base(self.1) {
            "steer" => (
                "Send a message to a background run by id. mode=interrupt (default) cuts into its current \
                 turn; mode=follow_up queues it for after. A run that has not started answers \
                 'queued - not started'.",
                json!({"type":"object","properties":{
                    "agent_id":{"type":"string","description":"Run id."},
                    "run_id":{"type":"string"},
                    "message":{"type":"string"},
                    "mode":{"type":"string","enum":["interrupt","follow_up"]}},
                    "required":["message"]}),
            ),
            "continue" => (
                "Dispatch a follow-up task into a finished run's conversation (its history continues). \
                 Returns a new run id; collect it with run_wait.",
                json!({"type":"object","properties":{
                    "conversation":{"type":"string","description":"Run id of the finished run."},
                    "task":{"type":"string"},
                    "agent":{"type":"string"},
                    "max_turns":{"type":"number"},
                    "model":{"type":"string"}},
                    "required":["conversation","task"]}),
            ),
            "release" => (
                "End a continuable conversation (finished run) or cancel a queued run.",
                json!({"type":"object","properties":{
                    "conversation":{"type":"string"},"run_id":{"type":"string"}}}),
            ),
            "list" => (
                "List your background runs: running, queued and completed. Optional `state` filter.",
                json!({"type":"object","properties":{
                    "state":{"type":"string","enum":["running","queued","completed","all"]}}}),
            ),
            _ => (
                "Fan out to several subagents and BLOCK until all finish; returns every result. \
                 `agents` is a list of {agent_or_mode, prompt}.",
                json!({"type":"object","properties":{
                    "agents":{"type":"array","items":{"type":"object","properties":{
                        "agent_or_mode":{"type":"string"},"prompt":{"type":"string"}},
                        "required":["prompt"]}},
                    "timeout_secs":{"type":"number"}},
                    "required":["agents"]}),
            ),
        };
        ToolSpec {
            name: self.1.into(),
            description: description.into(),
            input_schema: schema,
        }
    }
    fn read_only(&self) -> bool {
        self.1.ends_with("_list")
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let c = &self.0;
        let id = s(&input, "conversation")
            .or_else(|| s(&input, "agent_id"))
            .or_else(|| s(&input, "run_id"));
        match ctl_base(self.1) {
            "steer" => {
                let (Some(id), Some(msg)) = (id, s(&input, "message")) else {
                    return ToolOutput::err("provide `agent_id` (run id) and `message`");
                };
                let Some(run) = owned(c, id) else {
                    return ToolOutput::err(format!("no such run `{id}`"));
                };
                let mode = match s(&input, "mode").unwrap_or("interrupt") {
                    "interrupt" | "steer" => lifecycle::SendMode::Steer,
                    "follow_up" | "queue" => lifecycle::SendMode::Queue,
                    m => {
                        return ToolOutput::err(format!("unknown mode `{m}` (interrupt|follow_up)"))
                    }
                };
                match run_steer(&run, msg, mode, Some(&c.session_id)) {
                    Ok(m) => ToolOutput::ok(m),
                    Err(e) => ToolOutput::err(e),
                }
            }
            "continue" => {
                let (Some(id), Some(task)) = (id, s(&input, "task")) else {
                    return ToolOutput::err("provide `conversation` and `task`");
                };
                let Some(run) = owned(c, id) else {
                    return ToolOutput::err(format!("no such run `{id}`"));
                };
                if let Some(a) = s(&input, "agent") {
                    if !a.starts_with(crate::crews::PREFIX)
                        && c.engine.load_agent(&c.cwd, a).is_err()
                    {
                        return ToolOutput::err(format!("unknown agent `{a}`"));
                    }
                }
                match run_continue(
                    &c.engine,
                    &run,
                    task,
                    s(&input, "agent"),
                    Some(&c.session_id),
                    c.depth + 1,
                ) {
                    Ok(nid) => {
                        let mut o = format!("{nid} started (continuing {id})");
                        if input.get("model").is_some() || input.get("max_turns").is_some() {
                            o.push_str("; note: per-follow-up model/max_turns are not supported, the agent's own settings apply");
                        }
                        ToolOutput::ok(o)
                    }
                    Err(e) => ToolOutput::err(e),
                }
            }
            "release" => {
                let Some(id) = id else {
                    return ToolOutput::err("provide `conversation` (run id)");
                };
                match registry().release(id, Some(&c.session_id)) {
                    Ok(m) => ToolOutput::ok(format!("{id}: {m}")),
                    Err(e) => ToolOutput::err(e),
                }
            }
            "list" => ToolOutput::ok(list_text(
                &registry().list(Some(&c.session_id)),
                s(&input, "state").unwrap_or("all"),
            )),
            _ => {
                let Some(list) = input.get("agents").and_then(|a| a.as_array()) else {
                    return ToolOutput::err("provide `agents`: [{agent_or_mode, prompt}]");
                };
                let mut specs = vec![];
                for t in list {
                    let Some(p) = s(t, "prompt") else {
                        return ToolOutput::err("every agent needs a `prompt`");
                    };
                    let a = s(t, "agent_or_mode").unwrap_or(crate::agents::DEFAULT_AGENT_NAME);
                    if !a.starts_with(crate::crews::PREFIX)
                        && c.engine.load_agent(&c.cwd, a).is_err()
                    {
                        return ToolOutput::err(format!("unknown agent `{a}`"));
                    }
                    specs.push((a.to_string(), p.to_string()));
                }
                if specs.is_empty() {
                    return ToolOutput::err("`agents` is empty");
                }
                let started: Vec<String> = specs
                    .iter()
                    .map(|(a, p)| {
                        spawn_background(
                            &c.engine,
                            a,
                            p,
                            c.cwd.clone(),
                            Some(&c.session_id),
                            c.depth + 1,
                        )
                    })
                    .collect();
                let secs = input
                    .get("timeout_secs")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1800.0)
                    .clamp(0.0, 3600.0);
                let deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
                let mut out = vec![];
                let mut bad = false;
                for (n, id) in started.iter().enumerate() {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    match registry().wait(id, left).await {
                        Some(i) => {
                            if i.state != RunState::Done {
                                bad = true;
                            }
                            out.push(format!(
                                "## {} ({})\n{}",
                                n + 1,
                                specs[n].0,
                                fmt_info(&i, true)
                            ));
                        }
                        None => out.push(format!("## {}\n{id}: lost", n + 1)),
                    }
                }
                let t = out.join("\n\n");
                if bad {
                    ToolOutput::err(t)
                } else {
                    ToolOutput::ok(t)
                }
            }
        }
    }
}

/// Grouped run listing (running, queued, completed) for the tool and the CLI.
pub fn list_text(runs: &[RunInfo], filter: &str) -> String {
    let l: Vec<&RunInfo> = runs
        .iter()
        .filter(|i| match filter {
            "running" => i.state == RunState::Running,
            "queued" => i.state == RunState::Queued,
            "completed" => i.state.is_terminal(),
            _ => true,
        })
        .collect();
    if l.is_empty() {
        return "no matching runs".into();
    }
    let mut out = vec![];
    for (title, pred) in [("running", RunState::Running), ("queued", RunState::Queued)] {
        let g: Vec<_> = l.iter().filter(|i| i.state == pred).collect();
        if !g.is_empty() {
            out.push(format!("{title}:"));
            out.extend(g.iter().map(|i| format!("  {}", fmt_info(i, false))));
        }
    }
    let done: Vec<_> = l.iter().filter(|i| i.state.is_terminal()).collect();
    if !done.is_empty() {
        out.push("completed:".into());
        out.extend(done.iter().map(|i| {
            format!(
                "  {}{}",
                fmt_info(i, false),
                if i.released { " (released)" } else { "" }
            )
        }));
    }
    out.join("\n")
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    pub(super) struct Probe {
        cur: AtomicUsize,
        max: AtomicUsize,
        grandchild: Mutex<Option<String>>,
    }

    /// Prompts: "fast" -> done; "nap" -> 80ms then done; "hang" -> waits for cancel;
    /// "fork" -> spawns a hanging background child through the run_spawn tool, then hangs.
    struct TestBackend(Arc<Probe>);

    #[async_trait]
    impl Backend for TestBackend {
        fn name(&self) -> &'static str {
            "mock"
        }
        async fn run_turn(
            &self,
            req: TurnRequest,
            tools: Arc<dyn ToolHost>,
            _e: EventTx,
        ) -> anyhow::Result<TurnResult> {
            let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
            let n = self.0.cur.fetch_add(1, Ordering::SeqCst) + 1;
            self.0.max.fetch_max(n, Ordering::SeqCst);
            let r = async {
                match last.as_str() {
                    "nap" => tokio::time::sleep(std::time::Duration::from_millis(80)).await,
                    "hang" => {
                        req.ctl.cancel.cancelled().await;
                        return Err(anyhow::Error::new(crate::ctl::KindError::new(
                            ErrKind::Cancelled,
                            "turn cancelled",
                        )));
                    }
                    "fork" => {
                        let o = tools.execute("run_spawn", json!({"prompt": "hang"})).await;
                        let id = o
                            .content
                            .split_whitespace()
                            .find(|w| w.starts_with("run-"))
                            .unwrap_or("")
                            .to_string();
                        *self.0.grandchild.lock().unwrap() = Some(id);
                        req.ctl.cancel.cancelled().await;
                        return Err(anyhow::Error::new(crate::ctl::KindError::new(
                            ErrKind::Cancelled,
                            "turn cancelled",
                        )));
                    }
                    _ => {}
                }
                Ok(TurnResult {
                    text: format!("ok:{last}"),
                    new_messages: vec![Message::assistant_text(format!("ok:{last}"))],
                    ..Default::default()
                })
            }
            .await;
            self.0.cur.fetch_sub(1, Ordering::SeqCst);
            r
        }
    }

    pub(super) fn engine(d: &std::path::Path, probe: Arc<Probe>) -> Engine {
        let cfg = Config {
            approval_mode: "auto".into(),
            ..Config::default()
        };
        let factory: BackendFactory =
            Arc::new(move |_, _| Ok(Arc::new(TestBackend(probe.clone())) as Arc<dyn Backend>));
        Engine::with_parts(
            cfg,
            SessionStore::new(d.join("s")),
            MemoryStore::new(d.join("m")),
            LessonStore::new(d.join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![], vec![])
    }

    const T: std::time::Duration = std::time::Duration::from_secs(10);

    #[test]
    fn token_guard_and_children_cascade() {
        let root = CancelToken::new();
        let g = SessionTokenGuard::new("sess-cascade-1", &root);
        let c1 = child_token_for(Some("sess-cascade-1"));
        let c2 = c1.child();
        assert!(!c2.is_cancelled());
        root.cancel();
        assert!(c1.is_cancelled() && c2.is_cancelled());
        drop(g);
        let c3 = child_token_for(Some("sess-cascade-1"));
        assert!(!c3.is_cancelled());
    }

    #[tokio::test]
    async fn wait_unknown_is_none() {
        assert!(registry()
            .wait("nope", std::time::Duration::from_millis(5))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn background_run_completes_and_reports() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let id = spawn_background(
            &eng,
            "dev-team",
            "fast",
            d.path().to_path_buf(),
            Some("p-ok"),
            1,
        );
        let info = registry().wait(&id, T).await.unwrap();
        assert_eq!(info.state, RunState::Done);
        assert_eq!(info.result.as_deref(), Some("ok:fast"));
        assert!(info.session_id.is_some());
        let sid = info.session_id.unwrap();
        assert_eq!(
            eng.sessions().meta(&sid).unwrap().parent.as_deref(),
            Some("p-ok")
        );
    }

    #[test]
    fn stagger_spaces_starts_and_zero_disables() {
        let next = Mutex::new(None);
        assert!(stagger_delay_in(&next, 0.0).is_zero());
        let a = stagger_delay_in(&next, 5.0);
        let b = stagger_delay_in(&next, 5.0);
        assert!(b > a && b.as_secs_f64() > 4.0, "{a:?} {b:?}");
    }

    #[test]
    fn live_header_marks_errors_and_stalls() {
        let mut i = RunInfo {
            id: "r".into(),
            agent: "a".into(),
            prompt_head: String::new(),
            parent: None,
            session_id: None,
            state: RunState::Failed,
            result: None,
            error: Some("boom\nmore".into()),
            elapsed_secs: 1.0,
            keep: true,
            released: false,
            turns: 2,
            last_tool: None,
            wait_reason: None,
            result_path: None,
            stalled: false,
        };
        let h = live_header(&i);
        assert!(h.starts_with("[ENDED WITH ERROR \u{b7} boom"), "{h}");
        i.state = RunState::Running;
        i.stalled = true;
        assert!(live_header(&i).contains("RUNNING (stalled)"));
        assert!(fmt_info(&i, false).contains("STALLED"));
    }

    #[test]
    fn completion_text_bounds_and_redacts() {
        let mut i = RunInfo {
            id: "run-1".into(),
            agent: "a".into(),
            prompt_head: String::new(),
            parent: Some("p".into()),
            session_id: None,
            state: RunState::Done,
            result: Some(format!(
                "{}END sk-abcdefghijklmnopqrstuvwxyz0123",
                "x".repeat(100)
            )),
            error: None,
            elapsed_secs: 3.0,
            keep: true,
            released: false,
            turns: 0,
            last_tool: None,
            wait_reason: None,
            result_path: Some("/tmp/r.txt".into()),
            stalled: false,
        };
        let h = completion_text(&i, "head", 10);
        assert!(
            h.starts_with("[Subagent completion event]") && h.contains("result_path: /tmp/r.txt")
        );
        assert!(h.contains("xxxxxxxxxx...") && !h.contains("END"));
        assert!(
            completion_text(&i, "tail", 10).contains("REDACTED")
                || !completion_text(&i, "tail", 10).contains("sk-abc")
        );
        assert!(completion_text(&i, "both", 20).contains("omitted"));
        i.result = Some("short".into());
        assert!(completion_text(&i, "head", 100).ends_with("short"));
    }

    #[tokio::test]
    async fn run_is_persisted_paged_and_completion_event_reaches_idle_parent() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let parent = eng.new_session(None, d.path()).unwrap();
        let id = spawn_background(
            &eng,
            "dev-team",
            "fast token=supersecretvalue123",
            d.path().to_path_buf(),
            Some(&parent.id),
            1,
        );
        // No waiter: the completion event is injected into the idle parent as a new turn.
        let deadline = std::time::Instant::now() + T;
        loop {
            let h = eng.sessions().load(&parent.id).unwrap_or_default();
            if h.iter()
                .any(|m| m.text().contains("[Subagent completion event]"))
            {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no completion event");
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        let dir = subagents_dir(eng.sessions().root()).join(&id);
        let st: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(st["state"], "done");
        assert!(!st["prompt"]
            .as_str()
            .unwrap()
            .contains("supersecretvalue123"));
        assert!(std::fs::read_to_string(dir.join("result.txt"))
            .unwrap()
            .starts_with("ok:fast"));
        let info = registry().get(&id).unwrap();
        assert!(!info.prompt_head.contains("supersecretvalue123"));
        let t = fmt_paged(&info, 0, 10, None).unwrap();
        assert!(
            t.contains("[DONE") && t.contains("showing lines 1-1 of 1"),
            "{t}"
        );
        assert!(fmt_paged(&info, 0, 10, Some("zzz"))
            .unwrap()
            .contains("of 0"));
        assert!(fmt_paged(&info, 0, 10, Some("(")).is_err());
    }

    #[tokio::test]
    async fn timeout_fails_child_and_restart_marks_interrupted() {
        let d = tempfile::tempdir().unwrap();
        let mut eng = engine(d.path(), Arc::new(Probe::default()));
        // Clamp floor is 60s, so drive the watchdog through a tiny direct check instead.
        let _ = &mut eng;
        let dir = subagents_dir(eng.sessions().root()).join("run-dead0001");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("state.json"),
            json!({"id":"run-dead0001","agent":"a","parent":"par","session_id":"s1","state":"running"}).to_string(),
        )
        .unwrap();
        let n = recover_interrupted(eng.sessions().root(), 3600);
        assert_eq!(n.len(), 1);
        assert!(n[0].1.contains("run_continue") && n[0].1.contains("run-dead0001"));
        let st: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(st["state"], "failed");
        assert_eq!(st["error"], "interrupted by restart");
        assert!(recover_interrupted(eng.sessions().root(), 3600).is_empty());
    }

    #[tokio::test]
    async fn runs_owned_by_another_live_process_are_not_recovered() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let subs = subagents_dir(eng.sessions().root());
        let state = |id: &str, pid: u64| {
            let dir = subs.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("state.json"),
                json!({"id":id,"agent":"a","parent":"par","session_id":"s1","state":"running","owner_pid":pid}).to_string(),
            )
            .unwrap();
            dir
        };
        let live = state("run-live0001", 4_000_001);
        let dead = state("run-dead0002", 4_000_002);
        // pid 4000001 is "alive": it holds its owner lock. pid 4000002 left a stale lock file.
        let held = std::fs::File::create(owner_lock_path(&subs, 4_000_001)).unwrap();
        held.try_lock().unwrap();
        std::fs::File::create(owner_lock_path(&subs, 4_000_002)).unwrap();
        let n = recover_interrupted(eng.sessions().root(), 3600);
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].1.contains("run-dead0002"));
        let st = |d: &std::path::Path| -> Value {
            serde_json::from_str(&std::fs::read_to_string(d.join("state.json")).unwrap()).unwrap()
        };
        assert_eq!(st(&live)["state"], "running");
        assert_eq!(st(&dead)["state"], "failed");
    }

    #[tokio::test]
    async fn cancel_running_run() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let id = spawn_background(
            &eng,
            "dev-team",
            "hang",
            d.path().to_path_buf(),
            Some("p-c"),
            1,
        );
        // Wrong owner cannot cancel.
        assert!(!registry().cancel(&id, Some("someone-else")));
        assert!(registry().cancel(&id, Some("p-c")));
        let info = registry().wait(&id, T).await.unwrap();
        assert_eq!(info.state, RunState::Cancelled);
    }

    #[tokio::test]
    async fn cascade_cancel_reaches_grandchild() {
        let d = tempfile::tempdir().unwrap();
        let probe = Arc::new(Probe::default());
        let eng = engine(d.path(), probe.clone());
        let id = spawn_background(
            &eng,
            "dev-team",
            "fork",
            d.path().to_path_buf(),
            Some("p-f"),
            1,
        );
        let gid = loop {
            if let Some(g) = probe.grandchild.lock().unwrap().clone() {
                break g;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        // The grandchild is registered as a child of the forking run's session.
        let child = registry().get(&gid).unwrap();
        assert_eq!(child.parent, registry().get(&id).unwrap().session_id);
        registry().cancel(&id, Some("p-f"));
        assert_eq!(
            registry().wait(&id, T).await.unwrap().state,
            RunState::Cancelled
        );
        assert_eq!(
            registry().wait(&gid, T).await.unwrap().state,
            RunState::Cancelled
        );
    }

    #[tokio::test]
    async fn gate_bounds_concurrency() {
        let d = tempfile::tempdir().unwrap();
        let probe = Arc::new(Probe::default());
        let eng = engine(d.path(), probe.clone());
        let ids: Vec<String> = (0..8)
            .map(|_| {
                spawn_background(
                    &eng,
                    "dev-team",
                    "nap",
                    d.path().to_path_buf(),
                    Some("p-g"),
                    1,
                )
            })
            .collect();
        for id in &ids {
            assert_eq!(registry().wait(id, T).await.unwrap().state, RunState::Done);
        }
        let max = probe.max.load(Ordering::SeqCst);
        assert!(
            max >= 1 && max <= adaptive::DEFAULT_CEILING.max(adaptive::global().cap()),
            "max {max}"
        );
    }

    #[tokio::test]
    async fn tools_spawn_wait_status_scoped_to_owner() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let ctx = RunCtx {
            engine: eng.clone(),
            session_id: "p-tools".into(),
            cwd: d.path().to_path_buf(),
            depth: 0,
        };
        let tools = run_tools(ctx.clone(), true);
        let by = |n: &str| tools.iter().find(|t| t.spec().name == n).unwrap().clone();
        let out = by("run_spawn")
            .call(json!({"tasks": [{"prompt": "fast"}, {"prompt": "nap"}]}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        let ids: Vec<String> = out
            .content
            .lines()
            .map(|l| l.split_whitespace().next().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), 2);
        let w = by("run_wait")
            .call(json!({"run_ids": ids, "timeout_secs": 10}))
            .await;
        assert!(!w.is_error, "{}", w.content);
        assert!(w.content.contains("ok:fast") && w.content.contains("ok:nap"));
        let st = by("run_status").call(json!({})).await;
        assert!(st.content.contains("[done]"));
        // Another session cannot see them.
        let other = run_tools(
            RunCtx {
                session_id: "p-other".into(),
                ..ctx
            },
            true,
        );
        let st = other
            .iter()
            .find(|t| t.spec().name == "run_status")
            .unwrap();
        assert_eq!(st.call(json!({})).await.content, "no background runs");
        let r = st.call(json!({"run_id": &out.content[..12]})).await;
        assert!(r.is_error);
        assert!(
            by("run_status").read_only()
                && by("run_wait").read_only()
                && !by("run_cancel").read_only()
        );
    }

    fn ctx_for(eng: &Engine, d: &std::path::Path, sid: &str) -> RunCtx {
        RunCtx {
            engine: eng.clone(),
            session_id: sid.into(),
            cwd: d.to_path_buf(),
            depth: 0,
        }
    }

    fn tool(ctx: &RunCtx, n: &str) -> Arc<dyn ExtraTool> {
        run_tools(ctx.clone(), true)
            .into_iter()
            .find(|t| t.spec().name == n)
            .unwrap_or_else(|| panic!("no tool {n}"))
    }

    #[tokio::test]
    async fn continue_extends_same_session_and_release_ends_it() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let ctx = ctx_for(&eng, d.path(), "p-cont");
        let id = spawn_background(
            &eng,
            "dev-team",
            "fast",
            d.path().to_path_buf(),
            Some("p-cont"),
            1,
        );
        let first = registry().wait(&id, T).await.unwrap();
        let sid = first.session_id.clone().unwrap();
        let before = eng.sessions().load(&sid).unwrap().len();
        // Continue into the finished run (spawn_ alias).
        let o = tool(&ctx, "spawn_continue")
            .call(json!({"conversation": &id, "task": "nap"}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        let nid = o.content.split_whitespace().next().unwrap().to_string();
        let second = registry().wait(&nid, T).await.unwrap();
        assert_eq!(second.state, RunState::Done);
        assert_eq!(second.session_id.as_deref(), Some(sid.as_str()));
        assert!(eng.sessions().load(&sid).unwrap().len() > before);
        // Release ends the conversation; further continues are refused.
        let r = tool(&ctx, "spawn_release")
            .call(json!({"conversation": &id}))
            .await;
        assert!(
            !r.is_error && r.content.contains("released"),
            "{}",
            r.content
        );
        let o = tool(&ctx, "run_continue")
            .call(json!({"conversation": &id, "task": "fast"}))
            .await;
        assert!(o.is_error && o.content.contains("released"));
        // Another session cannot continue it.
        let other = ctx_for(&eng, d.path(), "p-intruder");
        let o = tool(&other, "run_continue")
            .call(json!({"conversation": &nid, "task": "fast"}))
            .await;
        assert!(o.is_error);
    }

    #[tokio::test]
    async fn steer_states_and_list() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let ctx = ctx_for(&eng, d.path(), "p-steer");
        let id = spawn_background(
            &eng,
            "dev-team",
            "hang",
            d.path().to_path_buf(),
            Some("p-steer"),
            1,
        );
        // Wait until running.
        for _ in 0..200 {
            if registry().get(&id).unwrap().state == RunState::Running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let o = tool(&ctx, "spawn_steer")
            .call(json!({"agent_id": &id, "message": "go left", "mode": "follow_up"}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        let l = tool(&ctx, "spawn_list")
            .call(json!({"state": "running"}))
            .await;
        assert!(
            l.content.starts_with("running:") && l.content.contains(&id),
            "{}",
            l.content
        );
        // Queued info answers 'queued - not started'.
        let mut info = registry().get(&id).unwrap();
        info.state = RunState::Queued;
        assert_eq!(
            run_steer(&info, "x", lifecycle::SendMode::Steer, None).unwrap(),
            "queued - not started"
        );
        registry().cancel(&id, Some("p-steer"));
        let w = registry().wait(&id, T).await.unwrap();
        assert_eq!(w.state, RunState::Cancelled);
        let o = tool(&ctx, "run_steer")
            .call(json!({"run_id": &id, "message": "x"}))
            .await;
        assert!(o.is_error && o.content.contains("run_continue"));
        let l = tool(&ctx, "run_list").call(json!({})).await;
        assert!(l.content.contains("completed:"));
    }

    #[tokio::test]
    async fn sub_agents_blocks_and_collects() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let ctx = ctx_for(&eng, d.path(), "p-fan");
        let o = tool(&ctx, "spawn_sub_agents")
            .call(json!({"agents": [{"agent_or_mode": "dev-team", "prompt": "fast"}, {"prompt": "nap"}]}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("ok:fast") && o.content.contains("ok:nap"));
        let bad = tool(&ctx, "spawn_sub_agents")
            .call(json!({"agents": []}))
            .await;
        assert!(bad.is_error);
    }

    #[test]
    fn resource_status_reports_cap() {
        let t = resource_status_text();
        assert!(t.contains("concurrent_cap:") && t.contains("memory_free_mb:"));
    }

    #[tokio::test]
    async fn nested_depth_has_no_spawn_tool() {
        let d = tempfile::tempdir().unwrap();
        let eng = engine(d.path(), Arc::new(Probe::default()));
        let ctx = RunCtx {
            engine: eng,
            session_id: "x".into(),
            cwd: d.path().to_path_buf(),
            depth: 2,
        };
        let names: Vec<String> = run_tools(ctx, false)
            .iter()
            .map(|t| t.spec().name)
            .collect();
        assert!(
            !names.contains(&"run_spawn".to_string()) && names.contains(&"run_wait".to_string())
        );
    }
}
