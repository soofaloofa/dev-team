//! Heartbeat: periodic unattended processing of `HEARTBEAT.md` (one task per line).
//!
//! A task whose reply carries the `HEARTBEAT_KEEP` sentinel (or that errors, times out or ends with
//! an empty reply) stays in the file for the next beat; every other task is removed once it
//! finishes. Results go to a [`HeartbeatSink`] selected by an optional `<!-- deliver:... -->` tag.
//! The file is rewritten line-for-line: only the lines of finished tasks change.
//!
//! Heartbeat turns run through an [`AgentRunner`]; the CLI's runner never prompts, so a tool call
//! that needs approval is denied immediately instead of wedging an unattended pass.
use crate::cron::AgentRunner;
use crate::store::{atomic_write, FileLock};
use anyhow::Result;
use chrono::{DateTime, Duration as CDuration, Utc};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const KEEP_SENTINEL: &str = "HEARTBEAT_KEEP";
pub const DEFAULT_INTERVAL_SECS: u64 = 60;
pub const TASK_TIMEOUT_SECS: u64 = 1800;
/// Delay before a retained task runs again when keep-backoff is on: 1, 2, 4, 8, then 15 minutes.
pub const KEEP_LADDER_SECS: [i64; 5] = [60, 120, 240, 480, 900];
/// Agent session id shared by the tasks of one cycle.
pub const SESSION_PREFIX: &str = "heartbeat";
const MAX_DELIVERY: usize = 8000;

const TEMPLATE: &str = "# Heartbeat Tasks\n\n<!-- Add tasks below (one per line). dev-team picks them up on the next heartbeat. -->\n";

const KEEP_INJECTION: &str = "[heartbeat] This task runs unattended. If it is NOT finished, include the exact word HEARTBEAT_KEEP in your reply so it runs again on the next beat; otherwise reply with the final result only.\n\nTask: ";

pub fn heartbeat_file() -> PathBuf {
    crate::paths::home().join("HEARTBEAT.md")
}

fn outbox_file() -> PathBuf {
    crate::paths::home().join("heartbeat-outbox.jsonl")
}

// ---------------------------------------------------------------------------------------------
// parsing

/// Where a finished task's report goes. Anything that is not `silent` is handed to the sink with
/// the raw target so richer frontends (dashboard, chat) can route it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Deliver {
    /// No tag: the sink's default route.
    Default,
    /// `<!-- deliver:silent -->`: log only.
    Silent,
    /// `<!-- deliver:<target> -->`, e.g. `dashboard:chat-0` or `slack:C123`.
    Target(String),
}

impl Deliver {
    pub fn from_tag(content: &str) -> Self {
        let t = content.trim().trim_start_matches("deliver:").trim();
        if t.eq_ignore_ascii_case("silent") {
            Deliver::Silent
        } else if t.is_empty() {
            Deliver::Default
        } else {
            Deliver::Target(t.to_string())
        }
    }
    /// The delivery route this tag names; Err when the target is malformed.
    pub fn route(&self) -> Result<crate::delivery::Route> {
        match self {
            Deliver::Default => Ok(crate::delivery::Route::Default),
            Deliver::Silent => Ok(crate::delivery::Route::Silent),
            Deliver::Target(t) => crate::delivery::Route::parse(t),
        }
    }
    fn render(&self) -> Option<String> {
        match self {
            Deliver::Default => None,
            Deliver::Silent => Some("silent".into()),
            Deliver::Target(t) => Some(t.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HbTask {
    /// Zero-based line index in the file the task was read from.
    pub line: usize,
    pub text: String,
    pub deliver: Deliver,
}

impl HbTask {
    fn key(&self) -> (String, Deliver) {
        (self.text.clone(), self.deliver.clone())
    }
}

#[derive(Debug, Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
    closed: bool,
}

/// HTML comment spans over the whole text. A closed comment may cross lines; an opener with no
/// closer anywhere after it hides only the rest of its own line (and is reported).
fn comment_spans(text: &str, warnings: &mut Vec<String>) -> Vec<Span> {
    let mut spans = vec![];
    let mut pos = 0;
    while let Some(off) = text[pos..].find("<!--") {
        let start = pos + off;
        let after = start + 4;
        let close = ["-->", "--!>"]
            .iter()
            .filter_map(|c| text[after..].find(c).map(|i| (after + i, c.len())))
            .min();
        match close {
            Some((i, l)) => {
                spans.push(Span {
                    start,
                    end: i + l,
                    closed: true,
                });
                pos = i + l;
            }
            None => {
                let end = text[start..]
                    .find('\n')
                    .map(|i| start + i)
                    .unwrap_or(text.len());
                let line = text[..start].matches('\n').count() + 1;
                warnings.push(format!("HEARTBEAT.md line {line}: unclosed `<!--`"));
                spans.push(Span {
                    start,
                    end,
                    closed: false,
                });
                pos = end.max(after);
            }
        }
    }
    spans
}

fn strip_marker(s: &str) -> &str {
    let t = s.trim_start();
    // bullet: - * + or N. / N)
    let bytes = t.as_bytes();
    let mut n = 0;
    if !bytes.is_empty() && matches!(bytes[0], b'-' | b'*' | b'+') {
        n = 1;
    } else {
        let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && bytes.len() > digits && matches!(bytes[digits], b'.' | b')') {
            n = digits + 1;
        }
    }
    let t = if n > 0 && (t.len() == n || t[n..].starts_with(char::is_whitespace)) {
        t[n..].trim_start()
    } else {
        t
    };
    for cb in ["[ ]", "[x]", "[X]"] {
        if let Some(rest) = t.strip_prefix(cb) {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return rest.trim_start();
            }
        }
    }
    t
}

/// Parse tasks from file text. Returns the tasks and any warnings (stray comment openers).
pub fn parse_tasks(text: &str) -> (Vec<HbTask>, Vec<String>) {
    let mut warnings = vec![];
    let spans = comment_spans(text, &mut warnings);
    let mut tasks = vec![];
    let mut ls = 0;
    for (idx, raw) in text.split_inclusive('\n').enumerate() {
        let le = ls + raw.len();
        let body_end = ls + raw.trim_end_matches(['\n', '\r']).len();
        let mut visible = String::new();
        let mut deliver = Deliver::Default;
        let mut cur = ls;
        for sp in spans.iter().filter(|s| s.start < body_end && s.end > ls) {
            if sp.start > cur {
                visible.push_str(&text[cur..sp.start.min(body_end)]);
            }
            let inside = sp.start >= ls && sp.end <= le;
            if inside && sp.closed {
                let inner = text[sp.start + 4
                    ..sp.end
                        - if text[..sp.end].ends_with("--!>") {
                            4
                        } else {
                            3
                        }]
                    .trim();
                if inner.starts_with("deliver:") {
                    deliver = Deliver::from_tag(inner);
                }
            }
            cur = cur.max(sp.end.min(body_end));
        }
        if cur < body_end {
            visible.push_str(&text[cur..body_end]);
        }
        let t = visible.trim();
        if !t.is_empty() && !t.starts_with('#') {
            let task = strip_marker(t).trim();
            if !task.is_empty() {
                tasks.push(HbTask {
                    line: idx,
                    text: task.to_string(),
                    deliver,
                });
            }
        }
        ls = le;
    }
    (tasks, warnings)
}

/// Remove the lines of finished tasks (matched by text + deliver target, first occurrence first)
/// and leave every other byte alone. Parts of a multi-line comment that a removed line opened or
/// closed are kept.
pub fn rewrite_without(text: &str, finished: &[(String, Deliver)]) -> String {
    let (tasks, _) = parse_tasks(text);
    let mut pending: Vec<(String, Deliver)> = finished.to_vec();
    let mut drop_lines = std::collections::HashSet::new();
    for t in &tasks {
        if let Some(i) = pending.iter().position(|p| *p == t.key()) {
            pending.remove(i);
            drop_lines.insert(t.line);
        }
    }
    if drop_lines.is_empty() {
        return text.to_string();
    }
    let mut ignored = vec![];
    let spans = comment_spans(text, &mut ignored);
    let mut out = String::with_capacity(text.len());
    let mut ls = 0;
    for (idx, raw) in text.split_inclusive('\n').enumerate() {
        let le = ls + raw.len();
        if !drop_lines.contains(&idx) {
            out.push_str(raw);
        } else {
            let body_end = ls + raw.trim_end_matches(['\n', '\r']).len();
            let mut kept = String::new();
            for sp in spans.iter().filter(|s| s.start < body_end && s.end > ls) {
                let crosses = sp.start < ls || sp.end > body_end;
                if crosses {
                    kept.push_str(&text[sp.start.max(ls)..sp.end.min(body_end)]);
                }
            }
            if !kept.is_empty() {
                out.push_str(&kept);
                out.push_str(&raw[raw.trim_end_matches(['\n', '\r']).len()..]);
            }
        }
        ls = le;
    }
    out
}

/// Append a task line, starting a new line first when the file does not end with a newline.
pub fn append_task(path: &Path, text: &str, deliver: &Deliver) -> Result<()> {
    let task = text.replace(['\n', '\r'], " ");
    let task = task.trim();
    if task.is_empty() {
        anyhow::bail!("empty heartbeat task");
    }
    if let Err(e) = crate::governance::effective().permits_cron(None) {
        anyhow::bail!("governance: {e}");
    }
    let _g = FileLock::acquire(path)?;
    let mut cur = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => TEMPLATE.to_string(),
        Err(e) => return Err(e.into()),
    };
    if !cur.is_empty() && !cur.ends_with('\n') {
        cur.push('\n');
    }
    cur.push_str(&format!("- {task}"));
    if let Some(d) = deliver.render() {
        cur.push_str(&format!(" <!-- deliver:{d} -->"));
    }
    cur.push('\n');
    atomic_write(path, cur.as_bytes())
}

// ---------------------------------------------------------------------------------------------
// service

/// Receives the reports of finished (or noteworthy) heartbeat tasks.
pub trait HeartbeatSink: Send + Sync {
    fn deliver(&self, task: &str, target: &Deliver, body: &str);
}

/// Appends reports to `heartbeat-outbox.jsonl` (and the log); silent targets only log.
pub struct OutboxSink {
    file: PathBuf,
}
impl OutboxSink {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }
    pub fn default_location() -> Self {
        Self::new(outbox_file())
    }
}
impl HeartbeatSink for OutboxSink {
    fn deliver(&self, task: &str, target: &Deliver, body: &str) {
        let body = crate::redact::redact(body);
        tracing::info!(
            "heartbeat: {task}: {}",
            body.chars().take(200).collect::<String>()
        );
        if *target == Deliver::Silent {
            return;
        }
        let row = json!({
            "ts": Utc::now().to_rfc3339(),
            "task": task,
            "deliver": target.render(),
            "body": body.chars().take(MAX_DELIVERY).collect::<String>(),
        });
        if let Err(e) = crate::store::append_line(&self.file, &row.to_string()) {
            tracing::warn!("heartbeat: outbox write failed: {e:#}");
        }
    }
}

/// Routes reports: always an inbox note, plus the chat / dashboard target a task asked for
/// (`delivery::Router`). Sends run in the background; [`flush`](Self::flush) waits for them.
pub struct RoutingSink {
    router: Arc<crate::delivery::Router>,
    outbox: OutboxSink,
    pending: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl RoutingSink {
    pub fn new(router: crate::delivery::Router, outbox: OutboxSink) -> Self {
        Self {
            router: Arc::new(router),
            outbox,
            pending: Mutex::new(vec![]),
        }
    }
    pub fn real() -> Self {
        Self::new(
            crate::delivery::Router::real(),
            OutboxSink::default_location(),
        )
    }

    pub async fn route(&self, task: &str, target: &Deliver, body: &str) -> Result<()> {
        route_report(&self.router, task, target, body).await
    }

    /// Wait for every background delivery started so far.
    pub async fn flush(&self) {
        let hs: Vec<_> = std::mem::take(&mut *self.pending.lock().unwrap());
        for h in hs {
            let _ = h.await;
        }
    }
}

async fn route_report(
    router: &crate::delivery::Router,
    task: &str,
    target: &Deliver,
    body: &str,
) -> Result<()> {
    let route = target.route().unwrap_or_else(|e| {
        tracing::warn!("heartbeat: {e:#}; using the default route");
        crate::delivery::Route::Default
    });
    let title: String = task.chars().take(80).collect();
    let body: String = body.chars().take(MAX_DELIVERY).collect();
    router
        .post(
            &route,
            &crate::delivery::Post {
                source: "heartbeat".into(),
                title: format!("Heartbeat: {title}"),
                body,
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
}

impl HeartbeatSink for RoutingSink {
    fn deliver(&self, task: &str, target: &Deliver, body: &str) {
        self.outbox.deliver(task, target, body);
        if *target == Deliver::Silent {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (router, task, target, body) = (
            self.router.clone(),
            task.to_string(),
            target.clone(),
            body.to_string(),
        );
        let h = handle.spawn(async move {
            if let Err(e) = route_report(&router, &task, &target, &body).await {
                tracing::warn!("heartbeat: delivery of '{task}' failed: {e:#}");
            }
        });
        let mut p = self.pending.lock().unwrap();
        p.retain(|h| !h.is_finished());
        p.push(h);
    }
}

#[derive(Debug, Clone)]
pub struct HeartbeatSettings {
    pub file: PathBuf,
    pub interval: Duration,
    pub task_timeout: Duration,
    pub agent: String,
    pub keep_backoff: bool,
    pub cwd: PathBuf,
    /// Approval mode pinned for heartbeat turns (`readonly`: only reads are auto-approved).
    pub approval: Option<String>,
}

impl HeartbeatSettings {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            file: heartbeat_file(),
            interval: Duration::from_secs(DEFAULT_INTERVAL_SECS),
            task_timeout: Duration::from_secs(TASK_TIMEOUT_SECS),
            agent: "dev-team".into(),
            keep_backoff: false,
            cwd: cwd.into(),
            approval: Some("readonly".into()),
        }
    }
    /// `DEV_TEAM_HEARTBEAT_INTERVAL` (seconds; 0 disables) and `DEV_TEAM_HEARTBEAT_KEEP_BACKOFF`.
    pub fn from_env(cwd: impl Into<PathBuf>) -> Self {
        let mut s = Self::new(cwd);
        if let Ok(c) = crate::config::Config::load() {
            s.apply_config(&c.heartbeat);
        }
        if let Some(n) = std::env::var("DEV_TEAM_HEARTBEAT_INTERVAL")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            s.interval = Duration::from_secs(n);
        }
        if let Ok(v) = std::env::var("DEV_TEAM_HEARTBEAT_KEEP_BACKOFF") {
            s.keep_backoff = matches!(v.as_str(), "1" | "true" | "on" | "yes");
        }
        s
    }

    /// Apply the `[heartbeat]` config section (interval, keep_backoff, task_timeout_secs).
    pub fn apply_config(&mut self, c: &crate::config::HeartbeatCfg) {
        self.interval = Duration::from_secs(c.interval);
        self.keep_backoff = c.keep_backoff;
        if c.task_timeout_secs > 0 {
            self.task_timeout = Duration::from_secs(c.task_timeout_secs);
        }
    }
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub completed: Vec<String>,
    pub kept: Vec<String>,
    pub deferred: Vec<String>,
}

type MaintFn = Arc<dyn Fn() -> futures::future::BoxFuture<'static, Result<()>> + Send + Sync>;

struct Maintenance {
    name: String,
    every_ticks: u64,
    offset: u64,
    run: MaintFn,
}

struct KeepEntry {
    retains: u32,
    due: DateTime<Utc>,
}

pub struct Heartbeat {
    runner: Arc<dyn AgentRunner>,
    sink: Arc<dyn HeartbeatSink>,
    cfg: HeartbeatSettings,
    keep: Mutex<HashMap<(String, Deliver), KeepEntry>>,
    maint: Vec<Maintenance>,
    ticks: AtomicU64,
    processing: Arc<AtomicBool>,
}

enum Outcome {
    Complete(String),
    Keep(Option<String>),
}

pub fn contains_keep(s: &str) -> bool {
    s.to_uppercase().contains(KEEP_SENTINEL)
}

fn strip_keep(s: &str) -> String {
    let up = s.to_uppercase();
    let mut out = String::new();
    let mut pos = 0;
    while let Some(i) = up[pos..].find(KEEP_SENTINEL) {
        out.push_str(&s[pos..pos + i]);
        pos += i + KEEP_SENTINEL.len();
    }
    out.push_str(&s[pos..]);
    out.trim().to_string()
}

impl Heartbeat {
    pub fn new(
        runner: Arc<dyn AgentRunner>,
        sink: Arc<dyn HeartbeatSink>,
        cfg: HeartbeatSettings,
    ) -> Self {
        Self {
            runner,
            sink,
            cfg,
            keep: Mutex::new(HashMap::new()),
            maint: vec![],
            ticks: AtomicU64::new(0),
            processing: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Register a periodic job: runs on tick `n` when `n % every_ticks == offset`
    /// (tick numbering starts at 1). Failures are logged and never abort a beat.
    pub fn with_maintenance<F, Fut>(
        mut self,
        name: &str,
        every_ticks: u64,
        offset: u64,
        f: F,
    ) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        self.maint.push(Maintenance {
            name: name.into(),
            every_ticks: every_ticks.max(1),
            offset,
            run: Arc::new(move || Box::pin(f())),
        });
        self
    }

    /// Create `HEARTBEAT.md` with the empty template when missing.
    pub fn ensure_file(&self) -> Result<()> {
        let _g = FileLock::acquire(&self.cfg.file)?;
        if !self.cfg.file.exists() {
            atomic_write(&self.cfg.file, TEMPLATE.as_bytes())?;
        }
        Ok(())
    }

    fn due(&self, t: &HbTask, now: DateTime<Utc>) -> bool {
        if !self.cfg.keep_backoff {
            return true;
        }
        self.keep
            .lock()
            .unwrap()
            .get(&t.key())
            .is_none_or(|e| e.due <= now)
    }

    async fn run_task(&self, t: &HbTask, session: &str) -> Outcome {
        let prompt = format!(
            "{}{KEEP_INJECTION}{}",
            crate::ledger_tools::wake_prefix(&crate::paths::sessions_dir(), session),
            t.text
        );
        // Unattended turns never run with the user's auto-approve: the profile pins `readonly`
        // (reads allowed; everything else is denied and audited by the gate).
        let fut = crate::governance::with_surface(
            "heartbeat",
            crate::governance::with_approval(
                self.cfg.approval.as_deref(),
                self.runner.run_full(
                    &self.cfg.agent,
                    &prompt,
                    Some(session.to_string()),
                    &self.cfg.cwd,
                ),
            ),
        );
        match tokio::time::timeout(self.cfg.task_timeout, fut).await {
            Err(_) => {
                // Kill the in-flight turn before releasing the task so it cannot keep acting.
                self.runner.cancel_session(session);
                self.sink.deliver(
                    &t.text,
                    &t.deliver,
                    "heartbeat task timed out and will run again on the next beat",
                );
                Outcome::Keep(None)
            }
            Ok(Err(e)) => {
                tracing::warn!("heartbeat task '{}' failed: {e:#}", t.text);
                self.sink.deliver(
                    &t.text,
                    &t.deliver,
                    &format!("heartbeat task failed ({e:#}); it will run again on the next beat"),
                );
                Outcome::Keep(None)
            }
            Ok(Ok(o)) if o.ended_abnormally().is_some() => {
                // max_tokens, refusal, cancelled, max iterations: completion is unknown, so the
                // task stays and the partial text goes out behind a note naming the stop.
                let reason = o.ended_abnormally().unwrap_or("unknown").to_string();
                let note = format!("(note: stopped early: {reason}; will run again next beat)");
                let body = if o.text.trim().is_empty() {
                    note
                } else {
                    format!("{}\n{note}", o.text.trim())
                };
                self.sink.deliver(&t.text, &t.deliver, &body);
                Outcome::Keep(None)
            }
            Ok(Ok(o)) if o.text.trim().is_empty() => {
                // An empty reply says nothing about whether the work is done.
                self.sink.deliver(
                    &t.text,
                    &t.deliver,
                    "heartbeat task wrote no reply; it will run again on the next beat",
                );
                Outcome::Keep(None)
            }
            Ok(Ok(o)) if contains_keep(&o.text) => Outcome::Keep(Some(strip_keep(&o.text))),
            Ok(Ok(o)) => Outcome::Complete(o.text.trim().to_string()),
        }
    }

    /// Process every due task once and rewrite the file. Passes never overlap: a second caller
    /// while one is running gets an empty report.
    pub async fn process_once(&self) -> Result<PassReport> {
        if self.processing.swap(true, Ordering::SeqCst) {
            return Ok(PassReport::default());
        }
        // Another process (`heartbeat run` next to the gateway) may be mid-pass: tasks would
        // otherwise run, and be delivered, twice.
        let pass_lock = FileLock::try_acquire(&self.cfg.file.with_extension("pass"));
        let res = match pass_lock {
            Ok(Some(_held)) => self.process_inner().await,
            Ok(None) => Ok(PassReport::default()),
            Err(e) => Err(e),
        };
        self.processing.store(false, Ordering::SeqCst);
        res
    }

    async fn process_inner(&self) -> Result<PassReport> {
        let mut rep = PassReport::default();
        let text = match std::fs::read_to_string(&self.cfg.file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.keep.lock().unwrap().clear();
                return Ok(rep);
            }
            Err(e) => return Err(e.into()),
        };
        let (tasks, warnings) = parse_tasks(&text);
        for w in warnings {
            tracing::warn!("{w}");
        }
        {
            let live: std::collections::HashSet<_> = tasks.iter().map(|t| t.key()).collect();
            self.keep.lock().unwrap().retain(|k, _| live.contains(k));
        }
        if tasks.is_empty() {
            return Ok(rep);
        }
        let now = Utc::now();
        let session = format!("{SESSION_PREFIX}-{}", now.format("%Y%m%d%H%M%S"));
        for t in &tasks {
            if !self.due(t, now) {
                rep.deferred.push(t.text.clone());
                continue;
            }
            match self.run_task(t, &session).await {
                Outcome::Complete(body) => {
                    self.sink.deliver(&t.text, &t.deliver, &body);
                    self.keep.lock().unwrap().remove(&t.key());
                    // Drop the task from the file now, not at the end of the pass: a shutdown or
                    // crash during a later task must not re-run (and re-deliver) this one.
                    self.remove_finished(&[t.key()], &text)?;
                    rep.completed.push(t.text.clone());
                }
                Outcome::Keep(partial) => {
                    // Slack-style suppression: a retained task only reports its own notices.
                    let _ = partial;
                    let mut keep = self.keep.lock().unwrap();
                    let e = keep.entry(t.key()).or_insert(KeepEntry {
                        retains: 0,
                        due: now,
                    });
                    e.retains += 1;
                    let step =
                        KEEP_LADDER_SECS[(e.retains as usize - 1).min(KEEP_LADDER_SECS.len() - 1)];
                    e.due = Utc::now() + CDuration::seconds(step);
                    rep.kept.push(t.text.clone());
                }
            }
        }
        Ok(rep)
    }

    /// Remove finished tasks from the file. Re-reads under the lock so tasks appended
    /// mid-pass survive.
    fn remove_finished(&self, keys: &[(String, Deliver)], fallback: &str) -> Result<()> {
        let _g = FileLock::acquire(&self.cfg.file)?;
        let cur = std::fs::read_to_string(&self.cfg.file).unwrap_or_else(|_| fallback.to_string());
        let new = rewrite_without(&cur, keys);
        if new != cur {
            atomic_write(&self.cfg.file, new.as_bytes())?;
        }
        Ok(())
    }

    /// One heartbeat: run due maintenance, then (when no pass is still running) start a task pass
    /// in the background. Returns the pass handle so callers and tests can await it.
    pub fn tick(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let n = self.ticks.fetch_add(1, Ordering::SeqCst) + 1;
        for m in &self.maint {
            if n % m.every_ticks == m.offset % m.every_ticks {
                let (name, fut) = (m.name.clone(), (m.run)());
                tokio::spawn(async move {
                    if let Err(e) = fut.await {
                        tracing::warn!("heartbeat maintenance '{name}' failed: {e:#}");
                    }
                });
            }
        }
        if self.processing.load(Ordering::SeqCst) {
            return None;
        }
        let me = self.clone();
        Some(tokio::spawn(async move {
            if let Err(e) = me.process_once().await {
                tracing::warn!("Heartbeat task processing failed: {e:#}");
            }
        }))
    }

    /// Tick every `interval` until `stop` flips; waits for a running pass up to 10s on shutdown
    /// (a cancelled pass rewrites nothing, so its tasks stay in the file).
    pub async fn run(self: Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) -> Result<()> {
        if self.cfg.interval.is_zero() {
            return Ok(());
        }
        if let Err(e) = self.ensure_file() {
            tracing::warn!(
                "heartbeat: cannot create {}: {e:#}",
                self.cfg.file.display()
            );
        }
        let mut last: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            if *stop.borrow() {
                break;
            }
            if let Some(h) = self.tick() {
                last = Some(h);
            }
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.interval) => {}
                r = stop.changed() => { if r.is_err() || *stop.borrow() { break; } }
            }
        }
        if let Some(h) = last {
            let abort = h.abort_handle();
            if tokio::time::timeout(Duration::from_secs(10), h)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// CLI

#[derive(clap::Subcommand, Debug)]
pub enum HeartbeatCmd {
    /// List the tasks currently in HEARTBEAT.md.
    List,
    /// Append a task. `--deliver` adds a `<!-- deliver:... -->` tag (e.g. `silent`).
    Add {
        task: Vec<String>,
        #[arg(long)]
        deliver: Option<String>,
    },
    /// Process every task once and exit.
    Run,
    /// Print the HEARTBEAT.md path.
    Path,
}

pub async fn run_cmd(
    cmd: HeartbeatCmd,
    cwd: &Path,
    runner: impl FnOnce() -> Arc<dyn AgentRunner>,
) -> Result<()> {
    let cfg = HeartbeatSettings::from_env(cwd);
    match cmd {
        HeartbeatCmd::Path => println!("{}", cfg.file.display()),
        HeartbeatCmd::List => {
            let text = std::fs::read_to_string(&cfg.file).unwrap_or_default();
            let (tasks, warnings) = parse_tasks(&text);
            for w in warnings {
                eprintln!("warning: {w}");
            }
            for t in tasks {
                match t.deliver.render() {
                    Some(d) => println!("{}\t[{d}]", t.text),
                    None => println!("{}", t.text),
                }
            }
        }
        HeartbeatCmd::Add { task, deliver } => {
            let d = match deliver.as_deref() {
                None | Some("") => Deliver::Default,
                Some(x) => Deliver::from_tag(x),
            };
            d.route()?;
            append_task(&cfg.file, &task.join(" "), &d)?;
        }
        HeartbeatCmd::Run => {
            let sink = Arc::new(RoutingSink::real());
            let hb = Heartbeat::new(runner(), sink.clone(), cfg);
            let rep = hb.process_once().await?;
            sink.flush().await;
            println!(
                "completed={} kept={} deferred={}",
                rep.completed.len(),
                rep.kept.len(),
                rep.deferred.len()
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::testutil::FakeRunner;

    fn texts(s: &str) -> Vec<String> {
        parse_tasks(s).0.into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn parse_skips_headings_comments_and_strips_markers() {
        let md = "# Heartbeat Tasks\n\n<!-- Add tasks below -->\n- check pipeline\n* [ ] summarize PRs\n+ [x] done thing\n1. numbered\n2) paren\n-nospace\nplain line\n\n  \n";
        assert_eq!(
            texts(md),
            vec![
                "check pipeline",
                "summarize PRs",
                "done thing",
                "numbered",
                "paren",
                "-nospace",
                "plain line"
            ]
        );
    }

    #[test]
    fn multiline_and_unclosed_comments() {
        let md = "- a <!-- hidden\n- b\n--> tail\n- c\n";
        // `- a` keeps text before the opener; `- b` is inside the comment; `tail` follows `-->`.
        assert_eq!(texts(md), vec!["a", "tail", "c"]);
        // Unclosed opener hides only the rest of its own line and warns.
        let md = "- x <!-- never closed\n- y\n";
        let (t, w) = parse_tasks(md);
        assert_eq!(
            t.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            vec!["x", "y"]
        );
        assert_eq!(w.len(), 1);
        // Alternate closer.
        assert_eq!(texts("<!-- c --!>\n- z\n"), vec!["z"]);
    }

    #[test]
    fn deliver_tags() {
        let (t, _) = parse_tasks(
            "- one <!-- deliver:silent -->\n- two <!-- deliver:dashboard:chat-0 -->\n- three\n<!-- - four <!-- deliver:silent -->\n",
        );
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].deliver, Deliver::Silent);
        assert_eq!(t[1].deliver, Deliver::Target("dashboard:chat-0".into()));
        assert_eq!(t[2].deliver, Deliver::Default);
    }

    #[test]
    fn rewrite_drops_only_finished_lines_byte_for_byte() {
        let md = "# H\r\n- a\r\n- b <!-- deliver:silent -->\r\nkeep me\n- a\n";
        let out = rewrite_without(
            md,
            &[
                ("a".into(), Deliver::Default),
                ("b".into(), Deliver::Silent),
            ],
        );
        // First `a` and `b` go, the duplicate `a` and untouched lines survive verbatim.
        assert_eq!(out, "# H\r\nkeep me\n- a\n");
        // Nothing finished: identical.
        assert_eq!(rewrite_without(md, &[]), md);
        // A finished task whose line opens a multi-line comment keeps the comment intact.
        let md = "- t <!-- note\nmore -->\n- u\n";
        assert_eq!(
            rewrite_without(md, &[("t".into(), Deliver::Default)]),
            "<!-- note\nmore -->\n- u\n"
        );
        // Last line without a newline.
        assert_eq!(
            rewrite_without("- a\n- b", &[("b".into(), Deliver::Default)]),
            "- a\n"
        );
    }

    #[test]
    fn append_starts_new_line() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("HEARTBEAT.md");
        std::fs::write(&p, "- first").unwrap();
        append_task(&p, "second", &Deliver::Target("slack:C1".into())).unwrap();
        let s = std::fs::read_to_string(&p).unwrap();
        assert_eq!(s, "- first\n- second <!-- deliver:slack:C1 -->\n");
        assert_eq!(texts(&s), vec!["first", "second"]);
        let p2 = d.path().join("new.md");
        append_task(&p2, "x", &Deliver::Default).unwrap();
        assert!(std::fs::read_to_string(&p2)
            .unwrap()
            .starts_with("# Heartbeat Tasks"));
    }

    #[derive(Default)]
    struct Collect(Mutex<Vec<(String, Deliver, String)>>);
    impl HeartbeatSink for Collect {
        fn deliver(&self, task: &str, target: &Deliver, body: &str) {
            self.0
                .lock()
                .unwrap()
                .push((task.into(), target.clone(), body.into()));
        }
    }

    fn hb(
        d: &Path,
        replies: Vec<Result<&str, &str>>,
        backoff: bool,
    ) -> (Arc<Heartbeat>, Arc<FakeRunner>, Arc<Collect>) {
        let fake = FakeRunner::new(replies);
        let sink = Arc::new(Collect::default());
        let mut cfg = HeartbeatSettings::new(d);
        cfg.file = d.join("HEARTBEAT.md");
        cfg.keep_backoff = backoff;
        cfg.interval = Duration::from_millis(20);
        let h = Arc::new(Heartbeat::new(fake.clone(), sink.clone(), cfg));
        (h, fake, sink)
    }

    #[tokio::test]
    async fn pass_completes_keeps_and_retries() {
        let d = tempfile::tempdir().unwrap();
        let (h, fake, sink) = hb(
            d.path(),
            vec![
                Ok("all done"),
                Ok("3/5 processed heartbeat_keep"),
                Err("boom"),
                Ok("   "),
                Ok("fin"),
                Ok("fin"),
                Ok("fin"),
            ],
            false,
        );
        let f = d.path().join("HEARTBEAT.md");
        std::fs::write(
            &f,
            "# t\n- one\n- two <!-- deliver:silent -->\n- three\n- four\n",
        )
        .unwrap();
        let rep = h.process_once().await.unwrap();
        assert_eq!(rep.completed, vec!["one"]);
        assert_eq!(rep.kept, vec!["two", "three", "four"]);
        // Only the finished task's line is gone; the injection reminds the agent about the sentinel.
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "# t\n- two <!-- deliver:silent -->\n- three\n- four\n"
        );
        assert!(fake.calls()[0].1.contains("HEARTBEAT_KEEP"));
        // Same session shared by the cycle.
        let sessions: std::collections::HashSet<_> =
            fake.calls().into_iter().map(|c| c.2).collect();
        assert_eq!(sessions.len(), 1);
        let got = sink.0.lock().unwrap().clone();
        // Completed result delivered; kept task suppressed; empty reply gets a notice.
        assert!(got.iter().any(|g| g.0 == "one" && g.2 == "all done"));
        assert!(!got.iter().any(|g| g.0 == "two"));
        assert!(got
            .iter()
            .any(|g| g.0 == "four" && g.2.contains("no reply")));
        // Next pass: everything retried (default echo reply completes them).
        let rep = h.process_once().await.unwrap();
        assert_eq!(rep.completed.len(), 3);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "# t\n");
    }

    #[tokio::test]
    async fn keep_backoff_defers_retained_tasks() {
        let d = tempfile::tempdir().unwrap();
        let (h, fake, _) = hb(
            d.path(),
            vec![Ok("wip HEARTBEAT_KEEP"), Ok("fast done")],
            true,
        );
        std::fs::write(d.path().join("HEARTBEAT.md"), "- slow\n- fast\n").unwrap();
        let rep = h.process_once().await.unwrap();
        // "slow" kept, "fast" completes by echo.
        assert_eq!(rep.kept, vec!["slow"]);
        assert_eq!(rep.completed, vec!["fast"]);
        let calls = fake.calls().len();
        let rep = h.process_once().await.unwrap();
        assert_eq!(rep.deferred, vec!["slow"]);
        assert_eq!(fake.calls().len(), calls);
        // Task leaving the file clears its table entry.
        std::fs::write(d.path().join("HEARTBEAT.md"), "").unwrap();
        h.process_once().await.unwrap();
        assert!(h.keep.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn timeout_retains_with_notice() {
        struct Slow;
        #[async_trait::async_trait]
        impl AgentRunner for Slow {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("late".into())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(Collect::default());
        let mut cfg = HeartbeatSettings::new(d.path());
        cfg.file = d.path().join("HEARTBEAT.md");
        cfg.task_timeout = Duration::from_millis(50);
        std::fs::write(&cfg.file, "- long\n").unwrap();
        let h = Heartbeat::new(Arc::new(Slow), sink.clone(), cfg);
        let rep = h.process_once().await.unwrap();
        assert_eq!(rep.kept, vec!["long"]);
        assert!(sink.0.lock().unwrap()[0].2.contains("timed out"));
    }

    #[tokio::test]
    async fn append_during_pass_survives_and_passes_do_not_overlap() {
        struct AppendWhileRunning(PathBuf);
        #[async_trait::async_trait]
        impl AgentRunner for AppendWhileRunning {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                append_task(&self.0, "late addition", &Deliver::Default)?;
                Ok("ok".into())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("HEARTBEAT.md");
        std::fs::write(&f, "- first\n").unwrap();
        let mut cfg = HeartbeatSettings::new(d.path());
        cfg.file = f.clone();
        let h = Heartbeat::new(
            Arc::new(AppendWhileRunning(f.clone())),
            Arc::new(Collect::default()),
            cfg,
        );
        h.processing.store(true, Ordering::SeqCst);
        assert_eq!(h.process_once().await.unwrap(), PassReport::default());
        h.processing.store(false, Ordering::SeqCst);
        h.process_once().await.unwrap();
        assert_eq!(
            texts(&std::fs::read_to_string(&f).unwrap()),
            vec!["late addition"]
        );
    }

    #[tokio::test]
    async fn finished_task_is_removed_before_the_next_one_runs_and_passes_exclude_each_other() {
        struct Peek(PathBuf, std::sync::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl AgentRunner for Peek {
            async fn run(&self, _: &str, prompt: &str, _: Option<String>) -> Result<String> {
                let file = std::fs::read_to_string(&self.0).unwrap();
                if prompt.ends_with("second") {
                    self.1.lock().unwrap().push(file);
                }
                Ok("ok".into())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("HEARTBEAT.md");
        std::fs::write(&f, "- first\n- second\n").unwrap();
        let mut cfg = HeartbeatSettings::new(d.path());
        cfg.file = f.clone();
        let runner = Arc::new(Peek(f.clone(), Default::default()));
        let h = Heartbeat::new(runner.clone(), Arc::new(Collect::default()), cfg);
        // Another process holding the pass lock: this pass does nothing.
        let held = FileLock::try_acquire(&f.with_extension("pass"))
            .unwrap()
            .unwrap();
        assert_eq!(h.process_once().await.unwrap(), PassReport::default());
        drop(held);
        h.process_once().await.unwrap();
        let seen = runner.1.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert!(
            !seen[0].contains("first"),
            "first was still queued: {}",
            seen[0]
        );
    }

    #[tokio::test]
    async fn run_loop_ticks_runs_maintenance_and_stops() {
        let d = tempfile::tempdir().unwrap();
        let counter = Arc::new(AtomicU64::new(0));
        let (h, fake, _) = hb(d.path(), vec![Ok("ok")], false);
        let c = counter.clone();
        let h = Arc::new(Arc::try_unwrap(h).ok().unwrap().with_maintenance(
            "count",
            1,
            0,
            move || {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        ));
        std::fs::write(d.path().join("HEARTBEAT.md"), "- hello\n").unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let j = tokio::spawn(h.clone().run(rx));
        tokio::time::sleep(Duration::from_millis(150)).await;
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(3), j)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(counter.load(Ordering::SeqCst) >= 2);
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(
            std::fs::read_to_string(d.path().join("HEARTBEAT.md")).unwrap(),
            ""
        );
    }

    #[test]
    fn creates_template_and_outbox_redacts() {
        let d = tempfile::tempdir().unwrap();
        let (h, _, _) = hb(d.path(), vec![], false);
        h.ensure_file().unwrap();
        assert!(std::fs::read_to_string(d.path().join("HEARTBEAT.md"))
            .unwrap()
            .starts_with("# Heartbeat Tasks"));
        let o = OutboxSink::new(d.path().join("out.jsonl"));
        o.deliver("t", &Deliver::Default, "result");
        o.deliver("t", &Deliver::Silent, "quiet");
        let rows = std::fs::read_to_string(d.path().join("out.jsonl")).unwrap();
        assert_eq!(rows.lines().count(), 1);
        assert!(rows.contains("result"));
    }

    // ---- stop reasons, timeout cancel, profile, routing -----------------------------------

    struct Scripted {
        outcome: Mutex<Option<crate::cron::TurnOutcome>>,
        seen_approval: Mutex<Vec<Option<String>>>,
        cancelled: Mutex<Vec<String>>,
        hang: bool,
    }
    #[async_trait::async_trait]
    impl AgentRunner for Scripted {
        async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
            unreachable!("heartbeat uses run_full")
        }
        async fn run_full(
            &self,
            _: &str,
            _: &str,
            _: Option<String>,
            _: &Path,
        ) -> Result<crate::cron::TurnOutcome> {
            self.seen_approval
                .lock()
                .unwrap()
                .push(crate::governance::approval_override());
            if self.hang {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Ok(self.outcome.lock().unwrap().clone().unwrap())
        }
        fn cancel_session(&self, s: &str) {
            self.cancelled.lock().unwrap().push(s.into());
        }
    }
    fn scripted(text: &str, stop: Option<&str>, hang: bool) -> Arc<Scripted> {
        Arc::new(Scripted {
            outcome: Mutex::new(Some(crate::cron::TurnOutcome {
                text: text.into(),
                stop_reason: stop.map(String::from),
                tokens: None,
            })),
            seen_approval: Default::default(),
            cancelled: Default::default(),
            hang,
        })
    }
    fn hb_with(d: &Path, r: Arc<Scripted>) -> (Arc<Heartbeat>, Arc<Collect>) {
        let sink = Arc::new(Collect::default());
        let mut cfg = HeartbeatSettings::new(d);
        cfg.file = d.join("HEARTBEAT.md");
        cfg.task_timeout = Duration::from_millis(200);
        (Arc::new(Heartbeat::new(r, sink.clone(), cfg)), sink)
    }

    #[tokio::test]
    async fn abnormal_stop_keeps_the_task_and_delivers_partial_text_with_a_note() {
        for reason in ["max_tokens", "refusal", "cancelled", "max_iterations"] {
            let d = tempfile::tempdir().unwrap();
            let (h, sink) = hb_with(d.path(), scripted("half the report", Some(reason), false));
            let f = d.path().join("HEARTBEAT.md");
            std::fs::write(&f, "- summarise\n").unwrap();
            let rep = h.process_once().await.unwrap();
            assert_eq!(rep.kept, vec!["summarise"], "{reason}");
            assert!(rep.completed.is_empty());
            assert_eq!(std::fs::read_to_string(&f).unwrap(), "- summarise\n");
            let got = sink.0.lock().unwrap().clone();
            assert!(
                got[0]
                    .2
                    .starts_with("half the report\n(note: stopped early: "),
                "{:?}",
                got[0].2
            );
            assert!(got[0].2.contains(reason) && got[0].2.contains("will run again next beat"));
        }
        // A normal end_turn completes.
        let d = tempfile::tempdir().unwrap();
        let (h, _) = hb_with(d.path(), scripted("done", Some("end_turn"), false));
        std::fs::write(d.path().join("HEARTBEAT.md"), "- t\n").unwrap();
        assert_eq!(h.process_once().await.unwrap().completed, vec!["t"]);
    }

    #[tokio::test]
    async fn timeout_cancels_the_session_and_keeps_the_task() {
        let d = tempfile::tempdir().unwrap();
        let r = scripted("never", None, true);
        let (h, sink) = hb_with(d.path(), r.clone());
        std::fs::write(d.path().join("HEARTBEAT.md"), "- slow\n").unwrap();
        let rep = h.process_once().await.unwrap();
        assert_eq!(rep.kept, vec!["slow"]);
        assert_eq!(r.cancelled.lock().unwrap().len(), 1);
        assert!(r.cancelled.lock().unwrap()[0].starts_with("heartbeat-"));
        assert!(sink.0.lock().unwrap()[0].2.contains("timed out"));
    }

    #[tokio::test]
    async fn heartbeat_turns_run_with_the_read_only_profile_and_failures_are_reported() {
        let d = tempfile::tempdir().unwrap();
        let r = scripted("ok", None, false);
        let (h, _) = hb_with(d.path(), r.clone());
        std::fs::write(d.path().join("HEARTBEAT.md"), "- t\n").unwrap();
        h.process_once().await.unwrap();
        assert_eq!(
            r.seen_approval.lock().unwrap().clone(),
            vec![Some("readonly".to_string())]
        );

        // A failing task is retained and now says so.
        let d = tempfile::tempdir().unwrap();
        let (h, fake, sink) = hb(d.path(), vec![Err("provider down")], false);
        let _ = fake;
        std::fs::write(d.path().join("HEARTBEAT.md"), "- t\n").unwrap();
        assert_eq!(h.process_once().await.unwrap().kept, vec!["t"]);
        assert!(sink.0.lock().unwrap()[0].2.contains("provider down"));
    }

    #[test]
    fn deliver_targets_are_validated() {
        assert!(Deliver::from_tag("deliver:garbage").route().is_err());
        assert!(Deliver::from_tag("deliver:slack:nope").route().is_err());
        assert!(Deliver::from_tag("deliver:dashboard:chat-2")
            .route()
            .is_ok());
        assert!(Deliver::from_tag("deliver:prompt:dashboard:chat-0")
            .route()
            .is_ok());
        assert!(Deliver::Default.route().is_ok());
    }

    #[test]
    fn config_section_sets_interval_backoff_and_timeout() {
        let mut s = HeartbeatSettings::new("/w");
        s.apply_config(&crate::config::HeartbeatCfg {
            interval: 5,
            default_deliver: "messaging".into(),
            keep_backoff: true,
            task_timeout_secs: 90,
        });
        assert_eq!(s.interval, Duration::from_secs(5));
        assert!(s.keep_backoff);
        assert_eq!(s.task_timeout, Duration::from_secs(90));
    }

    #[tokio::test]
    async fn routing_sink_writes_inbox_and_routes_chat_targets() {
        let d = tempfile::tempdir().unwrap();
        let chat = Arc::new(crate::delivery::tests::Rec::default());
        let router = crate::delivery::tests::router(d.path(), chat.clone());
        let sink = RoutingSink::new(router, OutboxSink::new(d.path().join("out.jsonl")));
        sink.route("check ci", &Deliver::Default, "green")
            .await
            .unwrap();
        sink.route(
            "check ci",
            &Deliver::from_tag("deliver:slack:C00000042"),
            "red",
        )
        .await
        .unwrap();
        // A refused channel falls back to the owner DM.
        sink.route("x", &Deliver::from_tag("deliver:slack:C99999999"), "hey")
            .await
            .unwrap();
        let sent = chat.0.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0.channel, "C00000042");
        assert_eq!(sent[1].0.channel, "U00000001");
        // Silent delivers nothing; the trait path spawns and flushes.
        HeartbeatSink::deliver(&sink, "t", &Deliver::Silent, "quiet");
        HeartbeatSink::deliver(&sink, "t", &Deliver::Default, "loud");
        sink.flush().await;
        assert_eq!(chat.0.lock().unwrap().len(), 2);
    }
}
