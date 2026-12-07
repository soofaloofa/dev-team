//! The workflow interpreter: executes a [`Definition`] against an [`AgentRunner`] under hard
//! ceilings, streams a typed event journal, checkpoints every agent result and can resume.
//!
//! Semantics (ported from the KiroCrew dynamic-workflow engine):
//! * every `agent` step is a fresh isolated session unless it names `session`;
//! * a failed agent call resolves to `null` with a bounded, redacted reason on the
//!   `agent_finished` event (`on_error: fail` upgrades it to a run failure);
//! * a `schema` step is re-asked up to `retries` times, then resolves to `null`;
//! * `foreach` has no barrier between stages: each item flows through its own chain;
//! * ceilings (wall clock, agent calls, token budget, loop iterations) end the run with
//!   `run_failed` / `where = "ceiling"`; `run_started` is always first, exactly one terminal event last.
use super::expr::{self, truthy, Env};
use super::ports::Ports;
use super::schema;
use super::store::{CallRec, RunRecord, RunStatus, Store};
use super::{resolve_args, validate, Definition, Step, DEFAULT_LOOP_ITERATIONS};
use crate::cron::AgentRunner;
use crate::ctl::CancelToken;
use anyhow::{bail, Result};
use futures::future::BoxFuture;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const EVENT_TYPES: &[&str] = &[
    "run_started",
    "run_resumed",
    "phase_started",
    "agent_started",
    "agent_finished",
    "log",
    "budget_update",
    "approval_requested",
    "run_finished",
    "run_failed",
    "run_cancelled",
];
pub const MAX_AGENT_ERROR_CHARS: usize = 500;
/// `log` events written for failed fan-out items per run.
pub const MAX_ITEM_FAILURE_LOGS: u32 = 20;
const SUMMARY_CHARS: usize = 120;

/// One journal entry: the frozen five-key envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub run_id: String,
    pub seq: u64,
    pub ts: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
}

pub type ProgressFn = Arc<dyn Fn(&Event) + Send + Sync>;

pub struct RunOptions {
    pub args: Map<String, Value>,
    pub cwd: PathBuf,
    /// Overrides `limits.budget_total`.
    pub budget_total: Option<u64>,
    /// Overrides the wall-clock ceiling (tests); the definition's value is clamped to 60s..6h.
    pub timeout: Option<Duration>,
    pub cancel: CancelToken,
    pub progress: Option<ProgressFn>,
}

impl RunOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            args: Map::new(),
            cwd: cwd.into(),
            budget_total: None,
            timeout: None,
            cancel: CancelToken::new(),
            progress: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunSummary {
    pub run_id: String,
    pub status: RunStatus,
    pub result: Value,
    pub error: Option<String>,
    pub where_: Option<String>,
    /// Agent calls made or replayed.
    pub agents: u32,
    /// Of those, replayed from the checkpoint.
    pub replayed: u32,
}

#[derive(Debug)]
enum RunError {
    /// Local failure (bad expression, failed port): fails the run at top level, nulls one fan-out item.
    Exec(String),
    /// Fails the run even inside a fan-out (`on_error: fail`).
    Fatal(String),
    Ceiling(String),
    Cancelled,
}

impl RunError {
    fn rank(&self) -> u8 {
        match self {
            RunError::Cancelled => 3,
            RunError::Ceiling(_) => 2,
            RunError::Fatal(_) => 1,
            RunError::Exec(_) => 0,
        }
    }
}

enum LoopOut {
    Done(Value),
    Return(Value),
}

enum Flow {
    Next,
    Break,
    Return(Value),
}

#[derive(Clone)]
struct Scope {
    locals: Map<String, Value>,
    path: String,
    last: Value,
}

impl Scope {
    fn root() -> Self {
        let mut locals = Map::new();
        locals.insert("steps".into(), Value::Object(Map::new()));
        Self {
            locals,
            path: String::new(),
            last: Value::Null,
        }
    }
    fn set_step(&mut self, id: &str, v: Value) {
        if let Some(Value::Object(m)) = self.locals.get_mut("steps") {
            m.insert(id.to_string(), v);
        }
    }
}

struct Journal {
    run_id: String,
    store: Store,
    seq: Mutex<u64>,
    progress: Option<ProgressFn>,
    last_activity: Mutex<Instant>,
    /// Where the tamper-evident security log lives for this store.
    sel_dir: PathBuf,
    agent_calls: AtomicU32,
}

/// First 16 hex characters of the sha256 of `s`.
fn hash16(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(s.as_bytes()))[..16].to_string()
}

impl Journal {
    /// Security-log records for a run: started (author, runner, arg key names only, script
    /// hash), one per agent call and finished (result hash, call count). A failing sink never
    /// affects the run.
    fn audit(&self, kind: &str, data: &Value) {
        let (op, outcome, meta) = match kind {
            "run_started" => (
                "workflow.run_started",
                "invoked",
                json!({
                    "workflow": data["name"],
                    "author": std::env::var("USER").unwrap_or_default(),
                    "runner": "dev-team",
                    "arg_keys": data["args"].as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
                    "script_hash": data["script_hash"].as_str().map(|h| h.chars().take(16).collect::<String>()),
                }),
            ),
            "agent_finished" => {
                self.agent_calls.fetch_add(1, Ordering::SeqCst);
                let ok = data["ok"].as_bool().unwrap_or(false);
                (
                    "workflow.agent_call",
                    if ok { "completed" } else { "failed" },
                    json!({
                        "agent_id": data["agent_id"],
                        "call_index": data["agent_id"].as_str().and_then(|a| a.strip_prefix('a')).and_then(|n| n.parse::<u64>().ok()),
                        "ok": ok,
                        "has_schema": data["has_schema"],
                        "error": data["error"],
                    }),
                )
            }
            "run_finished" | "run_failed" | "run_cancelled" => (
                "workflow.run_finished",
                if kind == "run_finished" {
                    "completed"
                } else {
                    "failed"
                },
                json!({
                    "result_hash": hash16(&data["result"].to_string()),
                    "agent_calls": self.agent_calls.load(Ordering::SeqCst),
                    "status": kind,
                }),
            ),
            _ => return,
        };
        let ev = crate::store::sel::SecurityEvent::new("workflow", op, outcome)
            .with_source("workflow")
            .with_resources(&self.run_id)
            .with_metadata(meta);
        let dir = self.sel_dir.clone();
        let _ = std::panic::catch_unwind(move || crate::store::sel::log_best_effort(&dir, ev));
    }

    fn emit(&self, kind: &str, data: Value) -> Event {
        debug_assert!(EVENT_TYPES.contains(&kind), "unknown event type {kind}");
        let mut seq = self.seq.lock().unwrap();
        let ev = Event {
            run_id: self.run_id.clone(),
            seq: *seq,
            ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            kind: kind.to_string(),
            data,
        };
        *seq += 1;
        if let Ok(line) = serde_json::to_string(&ev) {
            if let Err(e) = self.store.append_event_line(&self.run_id, &line) {
                tracing::warn!("workflow journal write failed: {e:#}");
            }
        }
        *self.last_activity.lock().unwrap() = Instant::now();
        self.audit(&ev.kind, &ev.data);
        if let Some(p) = &self.progress {
            p(&ev);
        }
        ev
    }
}

struct Shared {
    def: Definition,
    run_id: String,
    args: Map<String, Value>,
    now: String,
    cwd: PathBuf,
    runner: Arc<dyn AgentRunner>,
    ports: Arc<dyn Ports>,
    store: Store,
    journal: Journal,
    vars: Mutex<Map<String, Value>>,
    replay: Mutex<BTreeMap<String, CallRec>>,
    counter: AtomicU32,
    replayed: AtomicU32,
    loop_iters: AtomicU32,
    failed_logs: AtomicU32,
    budget_total: Option<u64>,
    spent: AtomicU64,
    sem: tokio::sync::Semaphore,
    phase: Mutex<String>,
    announced: Mutex<BTreeSet<String>>,
    inflight: Mutex<BTreeMap<String, (String, Instant)>>,
    cancel: CancelToken,
    resumes: u32,
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n).collect();
        t.push('…');
        t
    }
}

fn describe_error(e: &anyhow::Error) -> String {
    clip(
        &crate::redact::redact(&format!("{e:#}")),
        MAX_AGENT_ERROR_CHARS,
    )
}

fn fingerprint(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    hex::encode(h.finalize())[..16].to_string()
}

fn safe_id(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub struct Runner {
    pub agents: Arc<dyn AgentRunner>,
    pub ports: Arc<dyn Ports>,
    pub store: Store,
}

impl Runner {
    pub fn new(agents: Arc<dyn AgentRunner>, ports: Arc<dyn Ports>, store: Store) -> Self {
        Self {
            agents,
            ports,
            store,
        }
    }

    /// Validate, record and execute a fresh run.
    pub async fn start(&self, def: &Definition, opts: RunOptions) -> Result<RunSummary> {
        let errs = validate(def);
        if !errs.is_empty() {
            bail!("invalid workflow:\n- {}", errs.join("\n- "));
        }
        let args = resolve_args(def, &opts.args).map_err(anyhow::Error::msg)?;
        let run_id = Store::new_run_id();
        let budget_total = opts.budget_total.or(def.limits.budget_total);
        let rec = RunRecord {
            run_id: run_id.clone(),
            name: def.name.clone(),
            status: RunStatus::Running,
            args: args.clone(),
            def_hash: def.hash(),
            definition: def.clone(),
            cwd: opts.cwd.clone(),
            started: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            finished: None,
            result: None,
            error: None,
            where_: None,
            resumes: 0,
            budget_total,
            derived_from: None,
            rerun_from: None,
        };
        self.store.save_run(&rec)?;
        let journal = self.journal(&run_id, 0, &opts);
        journal.emit(
            "run_started",
            json!({"name": def.name, "args": args, "script_hash": rec.def_hash, "budget_total": budget_total}),
        );
        Ok(self.drive(rec, journal, BTreeMap::new(), opts).await)
    }

    /// Continue a run that did not finish; completed agent calls replay from the checkpoint. A
    /// finished run just reports its result.
    pub async fn resume(&self, run_id: &str, mut opts: RunOptions) -> Result<RunSummary> {
        let mut rec = self.store.load_run(run_id)?;
        if rec.status == RunStatus::Finished {
            return Ok(RunSummary {
                run_id: rec.run_id,
                status: RunStatus::Finished,
                result: rec.result.unwrap_or(Value::Null),
                error: None,
                where_: None,
                agents: 0,
                replayed: 0,
            });
        }
        let errs = validate(&rec.definition);
        if !errs.is_empty() {
            bail!("stored definition is invalid:\n- {}", errs.join("\n- "));
        }
        let calls = self.store.load_calls(run_id);
        let next_seq = self
            .store
            .load_events(run_id)
            .last()
            .map(|e| e.seq + 1)
            .unwrap_or(0);
        rec.status = RunStatus::Running;
        rec.error = None;
        rec.where_ = None;
        rec.finished = None;
        rec.resumes += 1;
        opts.cwd = rec.cwd.clone();
        self.store.save_run(&rec)?;
        let journal = self.journal(run_id, next_seq, &opts);
        journal.emit(
            "run_resumed",
            json!({"resumes": rec.resumes, "checkpointed_calls": calls.len()}),
        );
        Ok(self.drive(rec, journal, calls, opts).await)
    }

    /// Map `--from` (a call index, or a step id / agent label seen in the run's journal) to the
    /// call index it names.
    pub fn resolve_from(&self, run_id: &str, from: &str) -> Result<u32> {
        if let Ok(n) = from.trim().parse::<u32>() {
            return Ok(n);
        }
        let want = from.trim();
        for e in self.store.load_events(run_id) {
            if e.kind != "agent_started" {
                continue;
            }
            let key_hit = e.data["key"]
                .as_str()
                .is_some_and(|k| k.rsplit('/').next() == Some(want));
            if key_hit || e.data["label"].as_str() == Some(want) {
                if let Some(i) = e.data["call_index"].as_u64() {
                    return Ok(i as u32);
                }
            }
        }
        bail!("no agent call matching `{want}` in run {run_id}")
    }

    /// Restart from call `from_index` as a NEW run: the unchanged prefix (calls with a lower index
    /// whose fingerprint still matches) replays without a model call, everything from `from_index`
    /// runs live. The original record stays as it was and the stored timeout and budget carry
    /// over. A supplied `def` that differs from the stored one voids the replay cache (the edit
    /// may change what any call means).
    pub async fn rerun(
        &self,
        run_id: &str,
        from_index: u32,
        def: Option<&Definition>,
        mut opts: RunOptions,
    ) -> Result<RunSummary> {
        let prior = self.store.load_run(run_id)?;
        let def_used = def.cloned().unwrap_or_else(|| prior.definition.clone());
        let errs = validate(&def_used);
        if !errs.is_empty() {
            bail!("invalid workflow:\n- {}", errs.join("\n- "));
        }
        let edited = def_used.hash() != prior.def_hash;
        let calls: BTreeMap<String, CallRec> = if edited {
            BTreeMap::new()
        } else {
            self.store
                .load_calls(run_id)
                .into_iter()
                .filter(|(_, c)| c.ok && c.idx.is_some_and(|i| i < from_index))
                .collect()
        };
        let new_id = Store::new_run_id();
        for c in calls.values() {
            self.store.append_call(&new_id, c)?;
        }
        opts.cwd = prior.cwd.clone();
        if opts.timeout.is_none() {
            opts.timeout = Some(Duration::from_secs(super::clamp_run_timeout(Some(
                prior.definition.limits.timeout_secs,
            ))));
        }
        let budget_total = opts.budget_total.or(prior.budget_total);
        let rec = RunRecord {
            run_id: new_id.clone(),
            name: def_used.name.clone(),
            status: RunStatus::Running,
            args: prior.args.clone(),
            def_hash: def_used.hash(),
            definition: def_used,
            cwd: prior.cwd.clone(),
            started: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            finished: None,
            result: None,
            error: None,
            where_: None,
            resumes: 0,
            budget_total,
            derived_from: Some(prior.run_id.clone()),
            rerun_from: Some(from_index),
        };
        self.store.save_run(&rec)?;
        let journal = self.journal(&new_id, 0, &opts);
        journal.emit(
            "run_started",
            json!({"name": rec.name, "args": rec.args, "script_hash": rec.def_hash,
                   "budget_total": budget_total, "derived_from": prior.run_id,
                   "from_index": from_index, "replayable_calls": calls.len(),
                   "definition_edited": edited}),
        );
        Ok(self.drive(rec, journal, calls, opts).await)
    }

    fn journal(&self, run_id: &str, seq: u64, opts: &RunOptions) -> Journal {
        Journal {
            run_id: run_id.to_string(),
            store: self.store.clone(),
            seq: Mutex::new(seq),
            progress: opts.progress.clone(),
            last_activity: Mutex::new(Instant::now()),
            sel_dir: if self.store.root() == crate::paths::home().join("workflows") {
                crate::paths::home()
            } else {
                self.store.root().to_path_buf()
            },
            agent_calls: AtomicU32::new(0),
        }
    }

    async fn drive(
        &self,
        mut rec: RunRecord,
        journal: Journal,
        calls: BTreeMap<String, CallRec>,
        opts: RunOptions,
    ) -> RunSummary {
        let begun = Instant::now();
        let def = rec.definition.clone();
        let timeout = opts.timeout.unwrap_or_else(|| {
            Duration::from_secs(super::clamp_run_timeout(Some(def.limits.timeout_secs)))
        });
        let sh = Arc::new(Shared {
            run_id: rec.run_id.clone(),
            args: rec.args.clone(),
            now: rec.started.clone(),
            cwd: rec.cwd.clone(),
            runner: self.agents.clone(),
            ports: self.ports.clone(),
            store: self.store.clone(),
            journal,
            vars: Mutex::new(Map::new()),
            counter: AtomicU32::new(0),
            replayed: AtomicU32::new(0),
            loop_iters: AtomicU32::new(0),
            failed_logs: AtomicU32::new(0),
            budget_total: rec.budget_total,
            // Calls already made by earlier invocations of this run count against the ceiling:
            // the budget belongs to the run, not to one process.
            spent: AtomicU64::new(calls.values().map(|c| c.spent()).sum()),
            replay: Mutex::new(calls),
            sem: tokio::sync::Semaphore::new(def.limits.concurrency.max(1)),
            phase: Mutex::new(String::new()),
            announced: Mutex::new(BTreeSet::new()),
            inflight: Mutex::new(BTreeMap::new()),
            cancel: opts.cancel.clone(),
            resumes: rec.resumes,
            def,
        });
        let outcome = {
            let sh2 = sh.clone();
            let body = async move {
                let mut scope = Scope::root();
                let flow = sh2.exec_steps(&sh2.def.steps, &mut scope).await?;
                match flow {
                    Flow::Return(v) => Ok(v),
                    _ => match &sh2.def.result {
                        Some(r) => sh2.eval_in(r, &scope),
                        None => Ok(scope.last.clone()),
                    },
                }
            };
            tokio::select! {
                biased;
                _ = sh.cancel.cancelled() => Err(RunError::Cancelled),
                _ = tokio::time::sleep(timeout) => Err(RunError::Ceiling(sh.timeout_message(timeout))),
                r = body => r,
            }
        };
        let agents = sh.counter.load(Ordering::SeqCst);
        let replayed = sh.replayed.load(Ordering::SeqCst);
        let (status, result, error, where_) = match outcome {
            Ok(v) => (RunStatus::Finished, v, None, None),
            Err(RunError::Cancelled) => (
                RunStatus::Cancelled,
                Value::Null,
                Some("cancelled".to_string()),
                Some("cancelled".to_string()),
            ),
            Err(RunError::Ceiling(m)) => (
                RunStatus::Failed,
                Value::Null,
                Some(m),
                Some("ceiling".to_string()),
            ),
            Err(RunError::Exec(m)) | Err(RunError::Fatal(m)) => (
                RunStatus::Failed,
                Value::Null,
                Some(m),
                Some("exec".to_string()),
            ),
        };
        let error = error.map(|e| clip(&crate::redact::redact(&e), 2000));
        match status {
            RunStatus::Finished => {
                sh.journal.emit(
                    "run_finished",
                    json!({"result": crate::redact::redact_value(&result), "duration_s": begun.elapsed().as_secs_f64()}),
                );
            }
            RunStatus::Cancelled => {
                sh.journal
                    .emit("run_cancelled", json!({"reason": "cancelled"}));
            }
            _ => {
                sh.journal
                    .emit("run_failed", json!({"error": error, "where": where_}));
            }
        }
        rec.status = status;
        rec.finished = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        rec.result = (status == RunStatus::Finished).then(|| crate::redact::redact_value(&result));
        rec.error = error.clone();
        rec.where_ = where_.clone();
        if let Err(e) = self.store.save_run(&rec) {
            tracing::warn!("workflow run record write failed: {e:#}");
        }
        RunSummary {
            run_id: rec.run_id,
            status,
            result,
            error,
            where_,
            agents,
            replayed,
        }
    }
}

impl Shared {
    fn timeout_message(&self, timeout: Duration) -> String {
        let silent = self
            .journal
            .last_activity
            .lock()
            .unwrap()
            .elapsed()
            .as_secs();
        let running: Vec<String> = self
            .inflight
            .lock()
            .unwrap()
            .iter()
            .map(|(id, (label, _))| format!("agent {id} \"{label}\""))
            .collect();
        if running.is_empty() {
            format!(
                "run exceeded {}s; no agent call in flight, no event for {silent}s",
                timeout.as_secs()
            )
        } else {
            format!(
                "run exceeded {}s; {} still running, no event for {silent}s",
                timeout.as_secs(),
                running.join(", ")
            )
        }
    }

    fn check_cancel(&self) -> Result<(), RunError> {
        if self.cancel.is_cancelled() {
            Err(RunError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn base_env(&self) -> Map<String, Value> {
        let spent = self.spent.load(Ordering::SeqCst);
        let mut m = Map::new();
        m.insert("args".into(), Value::Object(self.args.clone()));
        m.insert("consts".into(), Value::Object(self.def.consts.clone()));
        m.insert(
            "vars".into(),
            Value::Object(self.vars.lock().unwrap().clone()),
        );
        m.insert(
            "budget".into(),
            json!({
                "total": self.budget_total,
                "spent": spent,
                // null when unbounded (never infinity), so a script can test `budget.total` first.
                "remaining": self.budget_total.map(|t| t.saturating_sub(spent)),
            }),
        );
        m.insert("now".into(), Value::String(self.now.clone()));
        m.insert(
            "run".into(),
            json!({"id": self.run_id, "name": self.def.name}),
        );
        m
    }

    fn eval_in(&self, e: &Value, scope: &Scope) -> Result<Value, RunError> {
        let base = self.base_env();
        expr::eval(e, &Env::new(&base, &scope.locals)).map_err(RunError::Exec)
    }

    fn text_in(&self, e: &Value, scope: &Scope) -> Result<String, RunError> {
        Ok(expr::to_text(&self.eval_in(e, scope)?))
    }

    fn log(&self, msg: &str) {
        self.journal.emit(
            "log",
            json!({"message": clip(&crate::redact::redact(msg), 2000)}),
        );
    }

    fn announce_phase(&self, title: &str) {
        if title.is_empty() {
            return;
        }
        *self.phase.lock().unwrap() = title.to_string();
        let idx = {
            let mut a = self.announced.lock().unwrap();
            if !a.insert(title.to_string()) {
                return;
            }
            a.len()
        };
        self.journal
            .emit("phase_started", json!({"title": title, "phase_index": idx}));
    }

    fn exec_steps<'a>(
        &'a self,
        steps: &'a [Step],
        scope: &'a mut Scope,
    ) -> BoxFuture<'a, Result<Flow, RunError>> {
        Box::pin(async move {
            for (i, s) in steps.iter().enumerate() {
                self.check_cancel()?;
                if let Some(w) = &s.when {
                    if !truthy(&self.eval_in(w, scope)?) {
                        // A skipped step leaves null, not a stale value from an earlier iteration.
                        if let Some(id) = &s.id {
                            scope.set_step(id, Value::Null);
                        }
                        continue;
                    }
                }
                match self.exec_step(s, &s.id_or(i), scope).await? {
                    Flow::Next => {}
                    other => return Ok(other),
                }
            }
            Ok(Flow::Next)
        })
    }

    fn finish(&self, scope: &mut Scope, s: &Step, v: Value) {
        scope.last = v.clone();
        if let Some(id) = &s.id {
            scope.set_step(id, v);
        }
    }

    async fn exec_step(&self, s: &Step, id: &str, scope: &mut Scope) -> Result<Flow, RunError> {
        match s.kind.as_str() {
            "agent" => {
                let v = self.agent_step(s, id, scope).await?;
                self.finish(scope, s, v);
            }
            "set" => {
                let mut computed = vec![];
                for (k, e) in s.vars.as_ref().into_iter().flatten() {
                    computed.push((k.clone(), self.eval_in(e, scope)?));
                }
                let mut out = Map::new();
                {
                    let mut vars = self.vars.lock().unwrap();
                    for (k, v) in computed {
                        out.insert(k.clone(), v.clone());
                        vars.insert(k, v);
                    }
                }
                self.finish(scope, s, Value::Object(out));
            }
            "log" => {
                let m = self.text_in(s.message.as_ref().unwrap_or(&Value::Null), scope)?;
                self.log(&m);
            }
            "phase" => {
                let t = self.text_in(s.title.as_ref().unwrap_or(&Value::Null), scope)?;
                self.announce_phase(&t);
            }
            "break" => return Ok(Flow::Break),
            "return" => {
                let v = match &s.value {
                    Some(e) => self.eval_in(e, scope)?,
                    None => scope.last.clone(),
                };
                return Ok(Flow::Return(v));
            }
            "foreach" => {
                let v = self.foreach_step(s, id, scope).await?;
                self.finish(scope, s, v);
            }
            "parallel" => {
                let v = self.parallel_step(s, id, scope).await?;
                self.finish(scope, s, v);
            }
            "loop" => match self.loop_step(s, id, scope).await? {
                LoopOut::Done(v) => self.finish(scope, s, v),
                LoopOut::Return(v) => return Ok(Flow::Return(v)),
            },
            "state_get" => {
                let key = self.text_in(s.key.as_ref().unwrap_or(&Value::Null), scope)?;
                let got = self
                    .ports
                    .state_get(&self.def.name, &key)
                    .await
                    .map_err(|e| RunError::Exec(format!("state_get `{key}`: {e:#}")))?;
                let v = match got {
                    Some(v) => v,
                    None => match &s.default_ {
                        Some(d) => self.eval_in(d, scope)?,
                        None => Value::Null,
                    },
                };
                self.finish(scope, s, v);
            }
            "state_set" => {
                let key = self.text_in(s.key.as_ref().unwrap_or(&Value::Null), scope)?;
                let v = self.eval_in(s.value.as_ref().unwrap_or(&Value::Null), scope)?;
                self.ports
                    .state_set(&self.def.name, &key, v.clone())
                    .await
                    .map_err(|e| RunError::Exec(format!("state_set `{key}`: {e:#}")))?;
                self.finish(scope, s, v);
            }
            "cron_ensure" => {
                let sched = self.text_in(s.schedule.as_ref().unwrap_or(&Value::Null), scope)?;
                let job = self
                    .ports
                    .cron_ensure(
                        &self.def.name,
                        &sched,
                        s.timezone.as_deref(),
                        s.command.as_deref(),
                    )
                    .await
                    .map_err(|e| RunError::Exec(format!("cron_ensure `{sched}`: {e:#}")))?;
                self.finish(scope, s, Value::String(job));
            }
            "notify" => {
                let title = self.text_in(s.title.as_ref().unwrap_or(&Value::Null), scope)?;
                let body = match &s.body {
                    Some(b) => self.text_in(b, scope)?,
                    None => String::new(),
                };
                let prio = s.priority.as_deref().unwrap_or("default");
                self.ports
                    .notify(
                        &self.def.name,
                        &crate::redact::redact(&title),
                        &crate::redact::redact(&body),
                        prio,
                    )
                    .await
                    .map_err(|e| RunError::Exec(format!("notify: {e:#}")))?;
                self.finish(scope, s, Value::Bool(true));
            }
            "approve" => {
                let prompt = self.text_in(s.prompt.as_ref().unwrap_or(&Value::Null), scope)?;
                self.journal.emit(
                    "approval_requested",
                    json!({"prompt": clip(&crate::redact::redact(&prompt), 500), "approval_id": id}),
                );
                let ok = tokio::select! {
                    r = self.ports.approve(&self.def.name, &prompt) => r.map_err(|e| RunError::Exec(format!("approve: {e:#}")))?,
                    _ = self.cancel.cancelled() => return Err(RunError::Cancelled),
                };
                self.finish(scope, s, Value::Bool(ok));
            }
            other => return Err(RunError::Exec(format!("unknown step kind `{other}`"))),
        }
        Ok(Flow::Next)
    }

    /// Run one fan-out item body to a value.
    async fn run_body(
        &self,
        body: &[Step],
        mut sc: Scope,
        y: Option<&Value>,
    ) -> Result<Value, RunError> {
        match self.exec_steps(body, &mut sc).await? {
            Flow::Return(v) => Ok(v),
            _ => match y {
                Some(y) => self.eval_in(y, &sc),
                None => Ok(sc.last.clone()),
            },
        }
    }

    /// Settle every item result: a failed item becomes null (logged, capped) unless the error is
    /// run-level, in which case the strongest one is raised after everything has settled.
    fn settle(
        &self,
        what: &str,
        results: Vec<(usize, Result<Value, RunError>)>,
    ) -> Result<Value, RunError> {
        let mut out = vec![];
        let mut worst: Option<RunError> = None;
        for (i, r) in results {
            match r {
                Ok(v) => out.push(v),
                Err(RunError::Exec(m)) => {
                    if self.failed_logs.fetch_add(1, Ordering::SeqCst) < MAX_ITEM_FAILURE_LOGS {
                        self.log(&format!("{what} item {i} failed: {m}"));
                    }
                    out.push(Value::Null);
                }
                Err(e) => {
                    out.push(Value::Null);
                    if worst.as_ref().is_none_or(|w| e.rank() > w.rank()) {
                        worst = Some(e);
                    }
                }
            }
        }
        match worst {
            Some(e) => Err(e),
            None => Ok(Value::Array(out)),
        }
    }

    async fn foreach_step(&self, s: &Step, id: &str, scope: &Scope) -> Result<Value, RunError> {
        let over = self.eval_in(s.over.as_ref().unwrap_or(&Value::Null), scope)?;
        let list = match over {
            Value::Array(a) => a,
            Value::Null => vec![],
            _ => {
                return Err(RunError::Exec(format!(
                    "foreach `{id}`: `over` is not a list"
                )))
            }
        };
        let name = s.as_.clone().unwrap_or_else(|| "item".into());
        let limit = if s.parallel.unwrap_or(true) {
            s.limit.unwrap_or(16).max(1)
        } else {
            1
        };
        let body = s.steps.as_deref().unwrap_or(&[]);
        let y = s.yield_.as_ref();
        let futs = list.into_iter().enumerate().map(|(i, item)| {
            let mut sc = scope.clone();
            sc.locals.insert(name.clone(), item);
            sc.locals.insert("index".into(), json!(i));
            sc.path = format!("{}/{id}[{i}]", scope.path);
            async move { (i, self.run_body(body, sc, y).await) }
        });
        let results: Vec<_> = futures::stream::iter(futs).buffered(limit).collect().await;
        self.settle(&format!("foreach {id}"), results)
    }

    async fn parallel_step(&self, s: &Step, id: &str, scope: &Scope) -> Result<Value, RunError> {
        let futs = s
            .branches
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let mut sc = scope.clone();
                sc.path = format!(
                    "{}/{id}.{}",
                    scope.path,
                    b.id.clone().unwrap_or_else(|| i.to_string())
                );
                async move { (i, self.run_body(&b.steps, sc, None).await) }
            });
        let results = futures::future::join_all(futs).await;
        self.settle(&format!("parallel {id}"), results)
    }

    async fn loop_step(&self, s: &Step, id: &str, scope: &mut Scope) -> Result<LoopOut, RunError> {
        let max = s.max_iterations.unwrap_or(DEFAULT_LOOP_ITERATIONS);
        let body = s.steps.as_deref().unwrap_or(&[]);
        let base_path = scope.path.clone();
        let mut n = 0u32;
        let stopped;
        loop {
            self.check_cancel()?;
            if n >= max {
                stopped = "max_iterations";
                self.log(&format!("loop {id} stopped at max_iterations={max}"));
                break;
            }
            if let Some(w) = &s.while_ {
                scope.locals.insert("iteration".into(), json!(n));
                if !truthy(&self.eval_in(w, scope)?) {
                    stopped = "while";
                    break;
                }
            }
            if self.loop_iters.fetch_add(1, Ordering::SeqCst) + 1
                > self.def.limits.max_loop_iterations
            {
                return Err(RunError::Ceiling(format!(
                    "loop iteration ceiling ({}) reached in `{id}`",
                    self.def.limits.max_loop_iterations
                )));
            }
            scope.locals.insert("iteration".into(), json!(n));
            scope.path = format!("{base_path}/{id}#{n}");
            let flow = self.exec_steps(body, scope).await;
            scope.path = base_path.clone();
            n += 1;
            match flow? {
                Flow::Break => {
                    stopped = "break";
                    break;
                }
                // A `return` inside a loop ends the enclosing step list with that value.
                Flow::Return(v) => return Ok(LoopOut::Return(v)),
                Flow::Next => {}
            }
            if let Some(u) = &s.until {
                if truthy(&self.eval_in(u, scope)?) {
                    stopped = "until";
                    break;
                }
            }
        }
        Ok(LoopOut::Done(json!({"iterations": n, "stopped": stopped})))
    }

    async fn agent_step(&self, s: &Step, id: &str, scope: &Scope) -> Result<Value, RunError> {
        let prompt = self.text_in(s.prompt.as_ref().unwrap_or(&Value::Null), scope)?;
        let label = match &s.label {
            Some(l) => self.text_in(l, scope)?,
            None => clip(&crate::redact::redact(&prompt), 40),
        };
        let label = clip(&label, 80);
        let schema = s.schema.as_ref().and_then(|sc| self.def.schema_for(sc));
        let agent = s
            .agent
            .clone()
            .unwrap_or_else(|| crate::agents::DEFAULT_AGENT_NAME.to_string());
        let cwd = match &s.cwd {
            Some(c) => {
                let t = self.text_in(&Value::String(c.clone()), scope)?;
                let p = PathBuf::from(&t);
                if p.is_absolute() {
                    p
                } else {
                    self.cwd.join(p)
                }
            }
            None => self.cwd.clone(),
        };
        let key = format!("{}/{id}", scope.path);
        let schema_s = schema.as_ref().map(|v| v.to_string()).unwrap_or_default();
        let session_name = s.session.clone().unwrap_or_default();
        let fp = fingerprint(&[
            &prompt,
            &agent,
            &schema_s,
            &cwd.to_string_lossy(),
            &session_name,
        ]);

        let idx = self.counter.fetch_add(1, Ordering::SeqCst);
        if idx >= self.def.limits.max_agents {
            return Err(RunError::Ceiling(format!(
                "agent call cap ({}) reached",
                self.def.limits.max_agents
            )));
        }
        let hit = self
            .replay
            .lock()
            .unwrap()
            .get(&key)
            // Only successful calls replay: resuming exists to retry what failed.
            .filter(|r| r.fp == fp && r.ok)
            .cloned();
        // Replays cost nothing; only a live call needs headroom.
        if hit.is_none()
            && self
                .budget_total
                .is_some_and(|t| self.spent.load(Ordering::SeqCst) >= t)
        {
            return Err(RunError::Ceiling(
                "budget exhausted before agent call".into(),
            ));
        }
        let agent_id = format!("a{idx}");
        let phase = match &s.phase {
            Some(p) => {
                self.announce_phase(p);
                p.clone()
            }
            None => self.phase.lock().unwrap().clone(),
        };
        self.journal.emit(
            "agent_started",
            json!({"agent_id": agent_id, "label": label, "phase": phase, "call_index": idx, "key": key}),
        );
        self.inflight
            .lock()
            .unwrap()
            .insert(agent_id.clone(), (label.clone(), Instant::now()));

        let (ok, result, error, replayed) = match hit {
            Some(r) => {
                self.replayed.fetch_add(1, Ordering::SeqCst);
                (r.ok, r.result, r.error, true)
            }
            None => {
                let session = if session_name.is_empty() {
                    format!("wf{}r{}-{}", safe_id(&self.run_id), self.resumes, agent_id)
                } else {
                    format!("wf{}-s-{}", safe_id(&self.run_id), safe_id(&session_name))
                };
                let timeout = Duration::from_secs(
                    s.timeout_secs
                        .unwrap_or(self.def.limits.step_timeout_secs)
                        .max(1),
                );
                let live = self
                    .live_call(
                        &agent,
                        &prompt,
                        schema.as_ref(),
                        &session,
                        &cwd,
                        timeout,
                        s.retries,
                    )
                    .await;
                let (ok, result, error) = match live {
                    Ok(t) => t,
                    Err(e) => {
                        self.inflight.lock().unwrap().remove(&agent_id);
                        return Err(e);
                    }
                };
                let cost = ((prompt.len() + expr::to_text(&result).len()) as u64 / 4).max(1);
                let spent = self.spent.fetch_add(cost, Ordering::SeqCst) + cost;
                let rec = CallRec {
                    key: key.clone(),
                    fp: fp.clone(),
                    ok,
                    result: result.clone(),
                    error: error.clone(),
                    cost,
                    idx: Some(idx),
                };
                if let Err(e) = self.store.append_call(&self.run_id, &rec) {
                    tracing::warn!("workflow checkpoint write failed: {e:#}");
                }
                self.replay.lock().unwrap().insert(key.clone(), rec);
                if let Some(t) = self.budget_total {
                    self.journal.emit(
                        "budget_update",
                        json!({"spent": spent, "remaining": t.saturating_sub(spent)}),
                    );
                }
                (ok, result, error, false)
            }
        };
        self.inflight.lock().unwrap().remove(&agent_id);
        let summary = if result.is_null() {
            String::new()
        } else {
            clip(
                &crate::redact::redact(&expr::to_text(&result)),
                SUMMARY_CHARS,
            )
        };
        self.journal.emit(
            "agent_finished",
            json!({
                "agent_id": agent_id,
                "result_summary": summary,
                "ok": ok,
                "error": error.clone().unwrap_or_default(),
                "replayed": replayed,
                "has_schema": schema.is_some(),
            }),
        );
        if !ok && s.on_error.as_deref() == Some("fail") {
            return Err(RunError::Fatal(format!(
                "agent step `{id}` failed: {}",
                error.unwrap_or_default()
            )));
        }
        Ok(result)
    }

    /// One live call (with schema re-asks). `Err` only for cancellation.
    #[allow(clippy::too_many_arguments)]
    async fn live_call(
        &self,
        agent: &str,
        prompt: &str,
        schema: Option<&Value>,
        session: &str,
        cwd: &std::path::Path,
        timeout: Duration,
        retries: Option<u32>,
    ) -> Result<(bool, Value, Option<String>), RunError> {
        let _permit = tokio::select! {
            p = self.sem.acquire() => p.map_err(|_| RunError::Exec("semaphore closed".into()))?,
            _ = self.cancel.cancelled() => return Err(RunError::Cancelled),
        };
        let attempts = if schema.is_some() {
            1 + retries.unwrap_or(schema::DEFAULT_SCHEMA_RETRIES)
        } else {
            1
        };
        let mut next = match schema {
            Some(sc) => schema::augment_prompt(prompt, sc),
            None => prompt.to_string(),
        };
        for _ in 0..attempts {
            let fut = crate::governance::with_surface(
                "workflow",
                self.runner
                    .run_in(agent, &next, Some(session.to_string()), cwd),
            );
            let res = tokio::select! {
                r = tokio::time::timeout(timeout, fut) => r,
                _ = self.cancel.cancelled() => return Err(RunError::Cancelled),
            };
            let text = match res {
                Ok(Ok(t)) => t,
                Ok(Err(e)) => return Ok((false, Value::Null, Some(describe_error(&e)))),
                Err(_) => {
                    return Ok((
                        false,
                        Value::Null,
                        Some(format!("timed out after {}s", timeout.as_secs())),
                    ))
                }
            };
            match schema {
                None => {
                    if text.trim().is_empty() {
                        return Ok((false, Value::Null, Some("agent returned no result".into())));
                    }
                    return Ok((true, Value::String(text), None));
                }
                Some(sc) => match schema::coerce_and_validate(&text, sc) {
                    Ok(v) => return Ok((true, v, None)),
                    Err(errs) => next = schema::reask_prompt(&errs, sc),
                },
            }
        }
        Ok((
            false,
            Value::Null,
            Some("no schema-valid result after bounded re-asks".into()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflows::ports::Ports;
    use async_trait::async_trait;

    type Reply = Box<dyn Fn(&str, usize) -> Result<String> + Send + Sync>;

    /// Scripted agent: `reply(prompt, n_calls_so_far)`; records `(prompt, session)`.
    struct Script {
        reply: Reply,
        calls: Mutex<Vec<(String, Option<String>)>>,
        delay: Duration,
    }
    impl Script {
        fn new(reply: impl Fn(&str, usize) -> Result<String> + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                reply: Box::new(reply),
                calls: Mutex::new(vec![]),
                delay: Duration::ZERO,
            })
        }
        fn slow(d: Duration) -> Arc<Self> {
            Arc::new(Self {
                reply: Box::new(|_, _| Ok("late".into())),
                calls: Mutex::new(vec![]),
                delay: d,
            })
        }
        fn count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }
    #[async_trait]
    impl AgentRunner for Script {
        async fn run(&self, agent: &str, prompt: &str, session: Option<String>) -> Result<String> {
            let n = {
                let mut c = self.calls.lock().unwrap();
                c.push((prompt.to_string(), session));
                c.len()
            };
            let _ = agent;
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            (self.reply)(prompt, n)
        }
    }

    #[derive(Default)]
    struct MemPorts {
        state: Mutex<BTreeMap<String, Value>>,
        crons: Mutex<Vec<(String, String)>>,
        notes: Mutex<Vec<(String, String)>>,
        answer: bool,
    }
    #[async_trait]
    impl Ports for MemPorts {
        async fn state_get(&self, w: &str, k: &str) -> Result<Option<Value>> {
            Ok(self.state.lock().unwrap().get(&format!("{w}/{k}")).cloned())
        }
        async fn state_set(&self, w: &str, k: &str, v: Value) -> Result<()> {
            self.state.lock().unwrap().insert(format!("{w}/{k}"), v);
            Ok(())
        }
        async fn cron_ensure(
            &self,
            w: &str,
            s: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<String> {
            self.crons.lock().unwrap().push((w.into(), s.into()));
            Ok("job1".into())
        }
        async fn notify(&self, _: &str, t: &str, b: &str, _: &str) -> Result<()> {
            self.notes.lock().unwrap().push((t.into(), b.into()));
            Ok(())
        }
        async fn approve(&self, _: &str, _: &str) -> Result<bool> {
            Ok(self.answer)
        }
    }

    struct Fx {
        _d: tempfile::TempDir,
        store: Store,
        ports: Arc<MemPorts>,
        cwd: PathBuf,
    }
    fn fx() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().join("wf"));
        let cwd = d.path().to_path_buf();
        Fx {
            _d: d,
            store,
            ports: Arc::new(MemPorts::default()),
            cwd,
        }
    }
    impl Fx {
        fn runner(&self, a: Arc<Script>) -> Runner {
            Runner::new(a, self.ports.clone(), self.store.clone())
        }
        fn opts(&self, args: Value) -> RunOptions {
            let mut o = RunOptions::new(&self.cwd);
            o.args = args.as_object().cloned().unwrap_or_default();
            o
        }
        fn events(&self, r: &RunSummary) -> Vec<Event> {
            self.store.load_events(&r.run_id)
        }
    }
    fn def(v: Value) -> Definition {
        serde_json::from_value(v).unwrap()
    }
    fn builtin(name: &str) -> Definition {
        Definition::parse(
            super::super::store::BUILTIN
                .iter()
                .find(|(n, _)| *n == name)
                .unwrap()
                .1,
        )
        .unwrap()
    }
    fn kinds(ev: &[Event]) -> Vec<&str> {
        ev.iter().map(|e| e.kind.as_str()).collect()
    }
    fn assert_stream_invariants(ev: &[Event]) {
        assert_eq!(ev[0].kind, "run_started");
        for (i, e) in ev.iter().enumerate() {
            assert_eq!(e.seq, i as u64, "contiguous seq");
            assert!(EVENT_TYPES.contains(&e.kind.as_str()));
        }
        let terminals = ev
            .iter()
            .filter(|e| {
                matches!(
                    e.kind.as_str(),
                    "run_finished" | "run_failed" | "run_cancelled"
                )
            })
            .count();
        assert_eq!(terminals, 1);
        assert!(matches!(
            ev.last().unwrap().kind.as_str(),
            "run_finished" | "run_failed" | "run_cancelled"
        ));
    }

    #[tokio::test]
    async fn happy_path_stream_and_result() {
        let f = fx();
        let d = def(json!({"name":"w","phases":["P"],"steps":[
            {"kind":"phase","title":"P"},
            {"kind":"log","message":"hello"},
            {"id":"a","kind":"agent","prompt":"say hi to {{args.who}}","phase":"P"},
            {"kind":"return","value":{"got":"{{steps.a}}"}}],
            "args":{"who":{"required":true}}}));
        let agent = Script::new(|p, _| Ok(format!("echo:{p}")));
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({"who":"bob"})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished);
        assert_eq!(r.result, json!({"got":"echo:say hi to bob"}));
        let ev = f.events(&r);
        assert_stream_invariants(&ev);
        assert_eq!(
            kinds(&ev),
            [
                "run_started",
                "phase_started",
                "log",
                "agent_started",
                "agent_finished",
                "run_finished"
            ]
        );
        assert_eq!(
            f.store.load_run(&r.run_id).unwrap().status,
            RunStatus::Finished
        );
        // Each agent call is its own isolated session.
        assert!(agent.calls.lock().unwrap()[0]
            .1
            .as_deref()
            .unwrap()
            .starts_with("wf"));
    }

    #[tokio::test]
    async fn invalid_definition_and_args_are_refused_before_running() {
        let f = fx();
        let bad = def(json!({"name":"w","steps":[{"kind":"agent"}]}));
        let a = Script::new(|_, _| Ok("x".into()));
        assert!(f
            .runner(a.clone())
            .start(&bad, f.opts(json!({})))
            .await
            .is_err());
        let ok = def(
            json!({"name":"w","args":{"a":{"required":true}},"steps":[{"kind":"log","message":"x"}]}),
        );
        assert!(f
            .runner(a.clone())
            .start(&ok, f.opts(json!({})))
            .await
            .is_err());
        assert_eq!(a.count(), 0);
    }

    #[tokio::test]
    async fn schema_reasks_in_same_session_then_succeeds() {
        let f = fx();
        let d = def(
            json!({"name":"w","schemas":{"s":{"type":"object","required":["n"],"properties":{"n":{"type":"integer"}}}},
            "steps":[{"id":"a","kind":"agent","prompt":"count","schema":"s"},{"kind":"return","value":"{{steps.a}}"}]}),
        );
        let agent = Script::new(|_, n| {
            Ok(if n == 1 {
                "I think five".into()
            } else {
                "```json\n{\"n\": 5}\n```".into()
            })
        });
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.result, json!({"n":5}));
        let calls = agent.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, calls[1].1, "re-ask continues the same session");
        assert!(calls[0].0.contains("JSON Schema"));
        assert!(calls[1].0.contains("not valid"));
    }

    #[tokio::test]
    async fn run_writes_workflow_records_to_the_security_log() {
        let f = fx();
        let d = def(
            json!({"name":"w","args":{"secret_arg":{"required":true}},"steps":[{"id":"a","kind":"agent","prompt":"hi"},{"kind":"return","value":{"a":"{{steps.a}}"}}]}),
        );
        let agent = Script::new(|_, _| Ok("fine".into()));
        let r = f
            .runner(agent)
            .start(&d, f.opts(json!({"secret_arg":"hunter2"})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished);
        let sel = crate::store::sel::Sel::at(f.store.root());
        let evs = sel.recent(10).unwrap();
        let ops: Vec<&str> = evs.iter().map(|e| e.operation.as_str()).collect();
        assert_eq!(
            ops,
            [
                "workflow.run_started",
                "workflow.agent_call",
                "workflow.run_finished"
            ]
        );
        assert!(evs.iter().all(|e| e.source == "workflow"));
        let raw = serde_json::to_string(&evs).unwrap();
        assert!(raw.contains("secret_arg") && !raw.contains("hunter2"));
        assert_eq!(evs[2].metadata["agent_calls"], 1);
        assert_eq!(evs[2].metadata["result_hash"].as_str().unwrap().len(), 16);
        assert!(sel.verify().unwrap().intact());
    }

    #[tokio::test]
    async fn schema_exhaustion_resolves_to_null_not_run_failure() {
        let f = fx();
        let d = def(
            json!({"name":"w","schemas":{"s":{"type":"object","required":["n"]}},
            "steps":[{"id":"a","kind":"agent","prompt":"count","schema":"s"},{"kind":"return","value":{"a":"{{steps.a}}"}}]}),
        );
        let agent = Script::new(|_, _| Ok("never json".into()));
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished);
        assert_eq!(r.result, json!({"a":null}));
        assert_eq!(agent.count(), 3, "1 attempt + 2 re-asks");
        let fin = f
            .events(&r)
            .into_iter()
            .find(|e| e.kind == "agent_finished")
            .unwrap();
        assert_eq!(fin.data["ok"], false);
        assert_eq!(
            fin.data["error"],
            "no schema-valid result after bounded re-asks"
        );
    }

    #[tokio::test]
    async fn failed_agent_is_null_unless_on_error_fail() {
        let f = fx();
        let mk = |on_error: Option<&str>| {
            let mut st = json!({"id":"a","kind":"agent","prompt":"p"});
            if let Some(o) = on_error {
                st["on_error"] = json!(o);
            }
            def(json!({"name":"w","steps":[st,{"kind":"return","value":{"a":"{{steps.a}}"}}]}))
        };
        let boom = Script::new(|_, _| Err(anyhow::anyhow!("boom token=supersecretvalue123")));
        let r = f
            .runner(boom.clone())
            .start(&mk(None), f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished);
        assert_eq!(r.result, json!({"a":null}));
        let fin = f
            .events(&r)
            .into_iter()
            .find(|e| e.kind == "agent_finished")
            .unwrap();
        let err = fin.data["error"].as_str().unwrap();
        assert!(
            err.contains("boom") && !err.contains("supersecretvalue123"),
            "{err}"
        );
        let r2 = f
            .runner(boom)
            .start(&mk(Some("fail")), f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r2.status, RunStatus::Failed);
        assert_eq!(r2.where_.as_deref(), Some("exec"));
        assert_stream_invariants(&f.events(&r2));
    }

    #[tokio::test]
    async fn review_changes_example_end_to_end() {
        let f = fx();
        let agent = Script::new(|p, _| {
            if p.contains("Adversarially verify") {
                // Only the security finding is real.
                let real = p.contains("security finding");
                Ok(format!("{{\"is_real\": {real}, \"reason\": \"r\"}}"))
            } else if p.contains("security issues") {
                Ok(r#"{"findings":[{"title":"sqli","file":"db.rs","detail":"d"}]}"#.into())
            } else if p.contains("correctness bugs") {
                Ok(
                    r#"{"findings":[{"title":"off by one","file":"a.rs","line":3,"detail":"d"}]}"#
                        .into(),
                )
            } else {
                Ok(r#"{"findings":[]}"#.into())
            }
        });
        let r = f
            .runner(agent.clone())
            .start(&builtin("review-changes"), f.opts(json!({"cr":"CR-9"})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished, "{:?}", r.error);
        assert_eq!(r.result["cr"], "CR-9");
        let conf = r.result["confirmed"].as_array().unwrap();
        assert_eq!(conf.len(), 1);
        assert_eq!(conf[0]["title"], "sqli");
        assert_eq!(conf[0]["verdict"]["is_real"], true);
        // 3 reviews + 2 verifications.
        assert_eq!(agent.count(), 5);
        let ev = f.events(&r);
        assert_stream_invariants(&ev);
        let phases: Vec<_> = ev
            .iter()
            .filter(|e| e.kind == "phase_started")
            .map(|e| e.data["title"].as_str().unwrap())
            .collect();
        assert_eq!(phases, ["Review", "Verify"]);
    }

    #[tokio::test]
    async fn bug_hunt_example_loops_until_dry_and_dedupes() {
        let f = fx();
        // Round 1: finders report overlapping bugs; later rounds find nothing new.
        let agent = Script::new(|p, _| {
            if p.starts_with("Is this a real bug?") {
                Ok(format!("{{\"real\": {}}}", p.contains("overflow")))
            } else if p.contains("logic/correctness") {
                Ok(r#"{"bugs":[{"file":"a.rs","line":1,"desc":"overflow in add"},{"file":"b.rs","desc":"typo"}]}"#.into())
            } else if p.contains("edge-case") {
                Ok(r#"{"bugs":[{"file":"a.rs","line":1,"desc":"overflow in add"}]}"#.into())
            } else {
                Ok(r#"{"bugs":[]}"#.into())
            }
        });
        let r = f
            .runner(agent.clone())
            .start(
                &builtin("exhaustive-bug-hunt"),
                f.opts(json!({"max_dry_rounds":2})),
            )
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished, "{:?}", r.error);
        assert_eq!(r.result["dry_rounds"], 2);
        assert_eq!(
            r.result["total_seen"], 2,
            "deduped across finders and rounds"
        );
        let confirmed = r.result["confirmed"].as_array().unwrap();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0]["file"], "a.rs");
        // Round 1: 3 finders + 2 judges; rounds 2-3 (dry): 3 finders each.
        assert_eq!(agent.count(), 3 + 2 + 3 + 3);
    }

    #[tokio::test]
    async fn bug_hunt_stops_early_when_budget_runs_low() {
        let f = fx();
        let agent = Script::new(|p, _| {
            Ok(if p.starts_with("Is this") {
                r#"{"real":true}"#.into()
            } else {
                r#"{"bugs":[{"file":"x","desc":"d"}]}"#.into()
            })
        });
        let mut o = f.opts(json!({"max_dry_rounds":5,"min_budget":1450}));
        o.budget_total = Some(1500);
        let r = f
            .runner(agent)
            .start(&builtin("exhaustive-bug-hunt"), o)
            .await
            .unwrap();
        // The estimated spend after round 1 pushes remaining below min_budget; the run ends cleanly.
        assert_eq!(r.status, RunStatus::Finished, "{:?}", r.error);
        assert!(f.events(&r).iter().any(|e| e.kind == "budget_update"));
        assert!(f.events(&r).iter().any(|e| e.kind == "log"
            && e.data["message"]
                .as_str()
                .unwrap()
                .contains("Budget nearly exhausted")));
    }

    #[tokio::test]
    async fn ticket_triage_example_uses_ports() {
        let f = fx();
        f.ports.state.lock().unwrap().insert(
            "ticket-triage/triage.noisy_resolvers".into(),
            json!(["spam-team"]),
        );
        let agent = Script::new(|p, _| {
            if p.starts_with("List my open") {
                Ok(r#"{"tickets":[
                    {"id":"T1","title":"db down","resolver":"core"},
                    {"id":"T2","title":"nag","resolver":"spam-team"},
                    {"id":"T3","title":"typo","resolver":"docs"}]}"#
                    .into())
            } else if p.starts_with("Triage ticket T1") {
                Ok(r#"{"priority":"P1","summary":"s"}"#.into())
            } else if p.starts_with("Triage ticket") {
                Ok(r#"{"priority":"noise","summary":"s"}"#.into())
            } else {
                Ok("DIGEST text".into())
            }
        });
        let r = f
            .runner(agent.clone())
            .start(&builtin("ticket-triage"), f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished, "{:?}", r.error);
        assert_eq!(r.result, json!({"triaged":2,"actionable":1}));
        // spam-team skipped: fetch + 2 triage + digest.
        assert_eq!(agent.count(), 4);
        assert_eq!(
            f.ports.crons.lock().unwrap().as_slice(),
            [("ticket-triage".to_string(), "0 9 * * *".to_string())]
        );
        assert_eq!(
            f.ports.state.lock().unwrap()["ticket-triage/triage.noisy_resolvers"],
            json!(["docs"])
        );
        let notes = f.ports.notes.lock().unwrap();
        assert_eq!(
            notes[0],
            (
                "Morning triage digest".to_string(),
                "DIGEST text".to_string()
            )
        );
    }

    #[tokio::test]
    async fn agent_cap_is_a_ceiling_failure() {
        let f = fx();
        let d = def(
            json!({"name":"w","limits":{"max_agents":2},"consts":{"xs":[1,2,3,4]},"steps":[
            {"kind":"foreach","over":"{{consts.xs}}","as":"x","parallel":false,"steps":[{"kind":"agent","prompt":"p{{x}}"}]}]}),
        );
        let agent = Script::new(|_, _| Ok("ok".into()));
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Failed);
        assert_eq!(r.where_.as_deref(), Some("ceiling"));
        assert!(r.error.as_ref().unwrap().contains("agent call cap"));
        assert_eq!(agent.count(), 2);
        assert_stream_invariants(&f.events(&r));
    }

    #[tokio::test]
    async fn token_budget_is_a_hard_ceiling() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"a","kind":"agent","prompt":"first"},
            {"id":"b","kind":"agent","prompt":"second"}]}));
        let agent = Script::new(|_, _| Ok("x".repeat(400)));
        let mut o = f.opts(json!({}));
        o.budget_total = Some(50);
        let r = f.runner(agent.clone()).start(&d, o).await.unwrap();
        assert_eq!(r.status, RunStatus::Failed);
        assert_eq!(r.where_.as_deref(), Some("ceiling"));
        assert!(r.error.unwrap().contains("budget exhausted"));
        assert_eq!(agent.count(), 1);
    }

    #[tokio::test]
    async fn resume_does_not_reset_the_token_budget() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"a","kind":"agent","prompt":"first"},
            {"id":"b","kind":"agent","prompt":"second"}]}));
        let agent = Script::new(|_, _| Ok("x".repeat(400)));
        let mut o = f.opts(json!({}));
        o.budget_total = Some(50);
        let r = f.runner(agent.clone()).start(&d, o).await.unwrap();
        assert_eq!(r.status, RunStatus::Failed);
        assert_eq!(agent.count(), 1);
        // Resuming replays call `a` for free but the 50-token ceiling is already spent.
        let mut o = f.opts(json!({}));
        o.budget_total = Some(50);
        let r2 = f.runner(agent.clone()).resume(&r.run_id, o).await.unwrap();
        assert_eq!(r2.status, RunStatus::Failed);
        assert_eq!(r2.where_.as_deref(), Some("ceiling"));
        assert_eq!(
            agent.count(),
            1,
            "no new live call after the budget was spent"
        );
    }

    #[tokio::test]
    async fn loop_ceiling_and_max_iterations() {
        let f = fx();
        let d = def(
            json!({"name":"w","limits":{"max_loop_iterations":3},"steps":[
            {"id":"l","kind":"loop","max_iterations":2,"steps":[{"kind":"set","vars":{"n":{"$add":[{"$default":["{{vars.n}}",0]},1]}}}]},
            {"kind":"return","value":{"n":"{{vars.n}}","l":"{{steps.l}}"}}]}),
        );
        let a = Script::new(|_, _| Ok("x".into()));
        let r = f
            .runner(a.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.result["n"], 2);
        assert_eq!(r.result["l"]["stopped"], "max_iterations");
        let d2 = def(
            json!({"name":"w","limits":{"max_loop_iterations":3},"steps":[
            {"kind":"loop","max_iterations":50,"steps":[{"kind":"log","message":"x"}]}]}),
        );
        let r2 = f.runner(a).start(&d2, f.opts(json!({}))).await.unwrap();
        assert_eq!(r2.where_.as_deref(), Some("ceiling"));
        assert!(r2.error.unwrap().contains("loop iteration ceiling"));
    }

    #[tokio::test]
    async fn loop_until_break_and_return() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"l","kind":"loop","until":{"$gte":["{{vars.n}}",3]},"steps":[
                {"kind":"set","vars":{"n":{"$add":[{"$default":["{{vars.n}}",0]},1]}}}]},
            {"id":"m","kind":"loop","steps":[
                {"kind":"break","when":{"$gte":["{{iteration}}",1]}}]},
            {"kind":"loop","steps":[{"kind":"return","value":"early"}]},
            {"kind":"return","value":"late"}]}));
        let r = f
            .runner(Script::new(|_, _| Ok("x".into())))
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.result, json!("early"));
        let rec = f.store.load_run(&r.run_id).unwrap();
        assert_eq!(rec.status, RunStatus::Finished);
    }

    #[tokio::test]
    async fn wall_clock_ceiling_names_running_agent() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[{"kind":"agent","label":"slowpoke","prompt":"p"}]}));
        let agent = Script::slow(Duration::from_secs(5));
        let mut o = f.opts(json!({}));
        o.timeout = Some(Duration::from_millis(80));
        let r = f.runner(agent).start(&d, o).await.unwrap();
        assert_eq!(r.status, RunStatus::Failed);
        assert_eq!(r.where_.as_deref(), Some("ceiling"));
        let e = r.error.unwrap();
        assert!(e.contains("agent a0 \"slowpoke\" still running"), "{e}");
    }

    #[tokio::test]
    async fn step_timeout_nulls_the_call() {
        let f = fx();
        let d = def(
            json!({"name":"w","steps":[{"id":"a","kind":"agent","prompt":"p","timeout_secs":1},
            {"kind":"return","value":{"a":"{{steps.a}}"}}]}),
        );
        let agent = Script::slow(Duration::from_secs(30));
        let r = f.runner(agent).start(&d, f.opts(json!({}))).await.unwrap();
        assert_eq!(r.result, json!({"a":null}));
        let fin = f
            .events(&r)
            .into_iter()
            .find(|e| e.kind == "agent_finished")
            .unwrap();
        assert!(fin.data["error"].as_str().unwrap().contains("timed out"));
    }

    #[tokio::test]
    async fn cancel_ends_run_cancelled() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[{"kind":"agent","prompt":"p"}]}));
        let o = f.opts(json!({}));
        let c = o.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.cancel();
        });
        let r = f
            .runner(Script::slow(Duration::from_secs(30)))
            .start(&d, o)
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Cancelled);
        let ev = f.events(&r);
        assert_stream_invariants(&ev);
        assert_eq!(ev.last().unwrap().kind, "run_cancelled");
    }

    #[tokio::test]
    async fn fanout_item_failures_become_null_and_log_capped() {
        let f = fx();
        let d = def(json!({"name":"w","consts":{"xs":[1,2,3]},"steps":[
            {"id":"each","kind":"foreach","over":"{{consts.xs}}","as":"x","steps":[
                {"id":"s","kind":"set","vars":{"y":{"$add":["{{x}}",{"$sub":["{{x}}","nan"]}]}}}],"yield":"{{vars.y}}"},
            {"kind":"return","value":"{{steps.each}}"}]}));
        let r = f
            .runner(Script::new(|_, _| Ok("x".into())))
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished);
        assert_eq!(r.result, json!([null, null, null]));
        let logs = f.events(&r).into_iter().filter(|e| e.kind == "log").count();
        assert_eq!(logs, 3);
    }

    #[tokio::test]
    async fn fanout_fatal_error_waits_for_siblings_then_fails() {
        let f = fx();
        let d = def(json!({"name":"w","consts":{"xs":["a","b","c"]},"steps":[
            {"kind":"foreach","over":"{{consts.xs}}","as":"x","steps":[
                {"kind":"agent","prompt":"{{x}}","on_error":"fail"}]}]}));
        let agent = Script::new(|p, _| {
            if p == "b" {
                Err(anyhow::anyhow!("nope"))
            } else {
                Ok("fine".into())
            }
        });
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Failed);
        assert_eq!(
            agent.count(),
            3,
            "siblings settle before the failure is raised"
        );
    }

    #[tokio::test]
    async fn parallel_branches_and_when_skip() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"p","kind":"parallel","branches":[
                {"id":"x","steps":[{"id":"a","kind":"agent","prompt":"A"}]},
                {"id":"y","steps":[{"id":"b","kind":"agent","prompt":"B"}]}]},
            {"id":"skipped","kind":"agent","prompt":"never","when":false},
            {"kind":"return","value":{"p":"{{steps.p}}","s":"{{steps.skipped}}"}}]}));
        let agent = Script::new(|p, _| Ok(p.to_lowercase()));
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.result, json!({"p":["a","b"],"s":null}));
        assert_eq!(agent.count(), 2);
    }

    #[tokio::test]
    async fn concurrency_is_bounded_run_wide() {
        let f = fx();
        let d = def(
            json!({"name":"w","limits":{"concurrency":2},"consts":{"xs":[1,2,3,4,5,6]},"steps":[
            {"kind":"foreach","over":"{{consts.xs}}","as":"x","steps":[{"kind":"agent","prompt":"{{x}}"}]}]}),
        );
        struct Gauge {
            cur: std::sync::atomic::AtomicUsize,
            max: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl AgentRunner for Gauge {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                let c = self.cur.fetch_add(1, Ordering::SeqCst) + 1;
                self.max.fetch_max(c, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                self.cur.fetch_sub(1, Ordering::SeqCst);
                Ok("x".into())
            }
        }
        let g = Arc::new(Gauge {
            cur: Default::default(),
            max: Default::default(),
        });
        let r = Runner::new(g.clone(), f.ports.clone(), f.store.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Finished);
        assert_eq!(g.max.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn rerun_from_a_call_replays_the_prefix_as_a_new_run() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"one","kind":"agent","prompt":"first"},
            {"id":"two","kind":"agent","prompt":"second {{steps.one}}"},
            {"id":"three","kind":"agent","prompt":"third {{steps.two}}"},
            {"kind":"return","value":{"one":"{{steps.one}}","two":"{{steps.two}}","three":"{{steps.three}}"}}]}));
        let a1 = Script::new(|p, _| Ok(format!("v1-{}", p.split_whitespace().next().unwrap())));
        let r1 = f
            .runner(a1.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r1.status, RunStatus::Finished);
        assert_eq!(a1.count(), 3);
        let before = f.store.load_run(&r1.run_id).unwrap();
        // Restart from step `two` (by id): only `one` replays, two and three run live.
        let a2 = Script::new(|p, _| {
            assert!(!p.starts_with("first"), "prefix must replay: {p}");
            Ok(format!("v2-{}", p.split_whitespace().next().unwrap()))
        });
        let runner = f.runner(a2.clone());
        let from = runner.resolve_from(&r1.run_id, "two").unwrap();
        assert_eq!(from, 1);
        assert_eq!(runner.resolve_from(&r1.run_id, "2").unwrap(), 2);
        assert!(runner.resolve_from(&r1.run_id, "nope").is_err());
        let r2 = runner
            .rerun(&r1.run_id, from, None, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r2.status, RunStatus::Finished, "{:?}", r2.error);
        assert_ne!(r2.run_id, r1.run_id);
        assert_eq!(r2.replayed, 1);
        assert_eq!(a2.count(), 2);
        assert_eq!(
            r2.result,
            json!({"one":"v1-first","two":"v2-second","three":"v2-third"})
        );
        // Lineage recorded; the original record and its result are untouched.
        let new = f.store.load_run(&r2.run_id).unwrap();
        assert_eq!(new.derived_from.as_deref(), Some(r1.run_id.as_str()));
        assert_eq!(new.rerun_from, Some(1));
        let after = f.store.load_run(&r1.run_id).unwrap();
        assert_eq!(after.result, before.result);
        assert_eq!(after.resumes, 0);
        // An edited definition voids the replay cache: everything runs live.
        let edited = def(json!({"name":"w","steps":[
            {"id":"one","kind":"agent","prompt":"first!"},
            {"id":"two","kind":"agent","prompt":"second {{steps.one}}"},
            {"kind":"return","value":"{{steps.two}}"}]}));
        let a3 = Script::new(|_, _| Ok("v3".into()));
        let r3 = f
            .runner(a3.clone())
            .rerun(&r1.run_id, 1, Some(&edited), f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!((r3.replayed, a3.count()), (0, 2));
    }

    #[tokio::test]
    async fn resume_replays_checkpointed_calls_and_continues() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"one","kind":"agent","prompt":"first"},
            {"id":"two","kind":"agent","prompt":"second {{steps.one}}","on_error":"fail"},
            {"kind":"return","value":{"one":"{{steps.one}}","two":"{{steps.two}}"}}]}));
        // First attempt: step two blows up.
        let a1 = Script::new(|p, _| {
            if p.starts_with("second") {
                Err(anyhow::anyhow!("flaky"))
            } else {
                Ok("R1".into())
            }
        });
        let r1 = f
            .runner(a1.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r1.status, RunStatus::Failed);
        assert_eq!(a1.count(), 2);
        // Resume: step one replays (no model call); step two runs live and succeeds.
        let a2 = Script::new(|p, _| {
            assert!(p.starts_with("second"), "first must not re-run: {p}");
            Ok("R2".into())
        });
        let r2 = f
            .runner(a2.clone())
            .resume(&r1.run_id, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r2.status, RunStatus::Finished, "{:?}", r2.error);
        assert_eq!(r2.result, json!({"one":"R1","two":"R2"}));
        assert_eq!(r2.replayed, 1);
        assert_eq!(a2.count(), 1);
        let ev = f.store.load_events(&r1.run_id);
        assert!(kinds(&ev).contains(&"run_resumed"));
        assert!(
            ev.windows(2).all(|w| w[1].seq == w[0].seq + 1),
            "seq continues across a resume"
        );
        let rec = f.store.load_run(&r1.run_id).unwrap();
        assert_eq!(rec.resumes, 1);
        // Resuming a finished run is a no-op report.
        let r3 = f
            .runner(a2.clone())
            .resume(&r1.run_id, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r3.result, json!({"one":"R1","two":"R2"}));
        assert_eq!(a2.count(), 1);
    }

    #[tokio::test]
    async fn resume_reruns_calls_whose_prompt_changed() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"a","kind":"agent","prompt":"p {{args.v}}"},
            {"id":"b","kind":"agent","prompt":"q","on_error":"fail"}],
            "args":{"v":{"default":"1"}}}));
        let a1 = Script::new(|p, _| {
            if p == "q" {
                Err(anyhow::anyhow!("x"))
            } else {
                Ok("ok".into())
            }
        });
        let r1 = f.runner(a1).start(&d, f.opts(json!({}))).await.unwrap();
        // Tamper with the stored arg so step one's fingerprint no longer matches.
        let mut rec = f.store.load_run(&r1.run_id).unwrap();
        rec.args.insert("v".into(), json!("2"));
        f.store.save_run(&rec).unwrap();
        let a2 = Script::new(|_, _| Ok("ok".into()));
        let r2 = f
            .runner(a2.clone())
            .resume(&r1.run_id, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r2.status, RunStatus::Finished);
        assert_eq!(r2.replayed, 0);
        assert_eq!(a2.count(), 2);
    }

    #[tokio::test]
    async fn approve_step_gates_follow_up() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"ok","kind":"approve","prompt":"deploy?"},
            {"id":"go","kind":"agent","prompt":"deploy","when":"{{steps.ok}}"},
            {"kind":"return","value":{"ok":"{{steps.ok}}","go":"{{steps.go}}"}}]}));
        let agent = Script::new(|_, _| Ok("deployed".into()));
        let r = f
            .runner(agent.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r.result, json!({"ok":false,"go":null}));
        assert_eq!(agent.count(), 0);
        assert!(f.events(&r).iter().any(|e| e.kind == "approval_requested"));
        let ports = Arc::new(MemPorts {
            answer: true,
            ..Default::default()
        });
        let r2 = Runner::new(agent.clone(), ports, f.store.clone())
            .start(&d, f.opts(json!({})))
            .await
            .unwrap();
        assert_eq!(r2.result, json!({"ok":true,"go":"deployed"}));
    }

    #[tokio::test]
    async fn secrets_in_results_and_logs_are_redacted_in_the_journal() {
        let f = fx();
        let d = def(json!({"name":"w","steps":[
            {"id":"a","kind":"agent","prompt":"p"},
            {"kind":"log","message":"key is {{steps.a}}"}]}));
        let agent = Script::new(|_, _| Ok("api_key=abcdef1234567890xyz".into()));
        let r = f.runner(agent).start(&d, f.opts(json!({}))).await.unwrap();
        let raw = std::fs::read_to_string(f.store.events_path(&r.run_id).unwrap()).unwrap();
        assert!(!raw.contains("abcdef1234567890xyz"), "{raw}");
    }
}
