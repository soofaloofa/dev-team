//! Background subagent runs: a process-wide registry, the `run_*` tools (spawn / status / wait /
//! cancel) and cascade cancellation (cancelling a parent turn or run cancels its children).
//!
//! Runs are admitted through the adaptive [`ConcurrencyGate`](crate::adaptive::ConcurrencyGate).
//! Only runs spawned from a root session (depth 1) take a slot; deeper runs execute inside their
//! ancestor's slot, which keeps nested spawning deadlock-free.
use crate::adaptive;
use crate::ctl::{classify, CancelToken, ErrKind};
use crate::engine::Engine;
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
}

struct Entry {
    info: RunInfo,
    token: CancelToken,
    started: Instant,
    ended: Option<Instant>,
    tx: watch::Sender<RunState>,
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
    s.chars().take(60).collect::<String>().replace('\n', " ")
}

impl RunRegistry {
    fn snapshot(e: &Entry) -> RunInfo {
        let mut i = e.info.clone();
        i.elapsed_secs = e
            .ended
            .unwrap_or_else(Instant::now)
            .duration_since(e.started)
            .as_secs_f64();
        i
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
            }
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

    /// Wait until `id` is terminal or `timeout` passes. None when the run is unknown.
    pub async fn wait(&self, id: &str, timeout: std::time::Duration) -> Option<RunInfo> {
        let mut rx = {
            let m = self.runs.lock().unwrap();
            m.get(id)?.tx.subscribe()
        };
        let _ = tokio::time::timeout(timeout, rx.wait_for(|s| s.is_terminal())).await;
        self.get(id)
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
    let reg = registry();
    let id = format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let token = child_token_for(parent);
    let (tx, _rx) = watch::channel(RunState::Queued);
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
            },
            token: token.clone(),
            started: Instant::now(),
            ended: None,
            tx,
        },
    );
    reg.set_state(&id, |_| {});

    let eng = engine.clone();
    let agent = agent.to_string();
    let prompt = prompt.to_string();
    let parent = parent.map(String::from);
    let rid = id.clone();
    tokio::spawn(crate::messaging::driver::inherit_chat(async move {
        let reg = registry();
        // Depth-1 runs take a slot; deeper ones run inside their ancestor's slot.
        let _permit = if depth <= 1 {
            let gate = adaptive::global().gate().clone();
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    reg.set_state(&rid, |i| i.state = RunState::Cancelled);
                    return;
                }
                p = async move { gate.acquire().await } => Some(p),
            }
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
            let m = eng.new_session(Some(&agent), &cwd)?;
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
        reg.set_state(&rid, |i| {
            i.state = RunState::Running;
            i.session_id = Some(sid.clone());
        });
        let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel();
        let drain = tokio::spawn(async move { while erx.recv().await.is_some() {} });
        let res = Box::pin(eng.run_turn_depth(&sid, &prompt, etx, depth, token.clone())).await;
        drain.abort();
        match res {
            Ok(r) if !token.is_cancelled() => {
                adaptive::global().record(adaptive::Outcome::Success);
                reg.set_state(&rid, |i| {
                    i.state = RunState::Done;
                    i.result = Some(r.text);
                });
            }
            Ok(r) => reg.set_state(&rid, |i| {
                i.state = RunState::Cancelled;
                i.result = Some(r.text);
            }),
            Err(e) => {
                let kind = classify(&e);
                if kind != ErrKind::Cancelled {
                    adaptive::global().record(adaptive::Outcome::from_kind(kind));
                }
                let cancelled = kind == ErrKind::Cancelled || token.is_cancelled();
                reg.set_state(&rid, |i| {
                    i.state = if cancelled {
                        RunState::Cancelled
                    } else {
                        RunState::Failed
                    };
                    i.error = Some(format!("{e:#}"));
                });
            }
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
    ];
    if allow_spawn {
        v.push(Arc::new(RunSpawnTool(ctx)));
    }
    v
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
                        "required": ["prompt"]}}
                }
            }),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let c = &self.0;
        let default_agent = crate::crews::agent_for(
            &input,
            s(&input, "agent").unwrap_or(crate::agents::DEFAULT_AGENT_NAME),
        );
        let mut tasks: Vec<(String, String)> = vec![];
        if let Some(p) = s(&input, "prompt") {
            tasks.push((default_agent.clone(), p.to_string()));
        }
        if let Some(ts) = input.get("tasks").and_then(|t| t.as_array()) {
            for t in ts {
                if let Some(p) = s(t, "prompt") {
                    tasks.push((
                        crate::crews::agent_for(t, s(t, "agent").unwrap_or(&default_agent)),
                        p.to_string(),
                    ));
                }
            }
        }
        if tasks.is_empty() {
            return ToolOutput::err("provide `prompt` or `tasks`");
        }
        for (a, _) in &tasks {
            if !a.starts_with(crate::crews::PREFIX) && c.engine.load_agent(&c.cwd, a).is_err() {
                return ToolOutput::err(format!("unknown agent `{a}`"));
            }
        }
        let mut out = String::new();
        for (a, p) in tasks {
            let id = spawn_background(
                &c.engine,
                &a,
                &p,
                c.cwd.clone(),
                Some(&c.session_id),
                c.depth + 1,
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
            input_schema: json!({"type": "object", "properties": {"run_id": {"type": "string"}}}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        if let Some(id) = s(&input, "run_id") {
            return match owned(&self.0, id) {
                Some(i) => ToolOutput::ok(fmt_info(&i, true)),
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
    struct Probe {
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

    fn engine(d: &std::path::Path, probe: Arc<Probe>) -> Engine {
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
