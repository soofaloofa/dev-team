//! Task runner: spec -> plan (LLM -> JSON steps) -> execute each step in its own session ->
//! validate (shell command or LLM judge) -> retry / replan -> checkpoint; resumable.
use crate::cron::AgentRunner;
use crate::ctl::CancelToken;
use crate::gitcoord::GitState;
use crate::store::atomic_write;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskSpec {
    #[serde(default)]
    pub title: Option<String>,
    pub goal: String,
    #[serde(default = "default_agent")]
    pub agent: String,
    #[serde(default)]
    pub cwd: PathBuf,
    /// Shell command that must exit 0 once the final step is done (used instead of the LLM judge).
    #[serde(default)]
    pub validate: Option<String>,
    /// Extra attempts per step after the first.
    #[serde(default = "default_retries")]
    pub max_retries: u32,
    /// How many times the remaining plan may be regenerated after a step exhausts its retries.
    #[serde(default = "default_replans")]
    pub max_replans: u32,
    /// Git coordination (worktree, per-step commits, diff review): None = automatic when `cwd`
    /// is inside a git repository, Some(false) = run in place.
    #[serde(default)]
    pub git: Option<bool>,
}

fn default_agent() -> String {
    "dev-team".into()
}
fn default_retries() -> u32 {
    2
}
fn default_replans() -> u32 {
    1
}

impl TaskSpec {
    pub fn new(goal: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            title: None,
            goal: goal.into(),
            agent: default_agent(),
            cwd: cwd.into(),
            validate: None,
            max_retries: default_retries(),
            max_replans: default_replans(),
            git: None,
        }
    }

    /// Parse a spec file body. `.json` is a serialized spec; anything else is markdown/text with
    /// optional `---` front matter (`agent`, `title`, `validate`, `cwd`, `max_retries`,
    /// `max_replans`) followed by the goal.
    pub fn parse(text: &str, is_json: bool, default_cwd: &Path) -> Result<Self> {
        let mut spec = if is_json {
            serde_json::from_str::<TaskSpec>(text).context("parse task spec json")?
        } else {
            let mut spec = TaskSpec::new("", default_cwd);
            let mut body = text;
            let trimmed = text.trim_start();
            if let Some(rest) = trimmed.strip_prefix("---") {
                if let Some(end) = rest.find("\n---") {
                    let (fm, after) = rest.split_at(end);
                    body = after[4..].trim_start_matches(['\r', '\n']);
                    for line in fm.lines() {
                        let Some((k, v)) = line.split_once(':') else {
                            continue;
                        };
                        let v = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
                        match k.trim() {
                            "agent" if !v.is_empty() => spec.agent = v,
                            "title" if !v.is_empty() => spec.title = Some(v),
                            "validate" | "validation" if !v.is_empty() => spec.validate = Some(v),
                            "cwd" if !v.is_empty() => spec.cwd = PathBuf::from(v),
                            "max_retries" => spec.max_retries = v.parse().context("max_retries")?,
                            "max_replans" => spec.max_replans = v.parse().context("max_replans")?,
                            "git" => {
                                spec.git = Some(!matches!(v.as_str(), "false" | "no" | "off" | "0"))
                            }
                            _ => {}
                        }
                    }
                }
            }
            spec.goal = body.trim().to_string();
            spec
        };
        if spec.cwd.as_os_str().is_empty() {
            spec.cwd = default_cwd.to_path_buf();
        }
        if spec.goal.trim().is_empty() {
            bail!("task spec has an empty goal");
        }
        Ok(spec)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Failed,
    /// Dropped by a replan; kept as history.
    Skipped,
    /// The run was cancelled before this step finished.
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Step {
    pub n: u32,
    pub title: String,
    pub instructions: String,
    /// Shell command validating this step; None = LLM judge (or spec.validate on the last step).
    #[serde(default)]
    pub validate: Option<String>,
    pub status: StepStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Session handed to the runner; stable so retries continue the same conversation.
    pub session: String,
    /// Ask the approval gate before the step runs (warn and continue when no gate is attached).
    #[serde(default)]
    pub requires_approval: bool,
    /// Like `requires_approval`, but fails the run when no gate is attached (never unattended).
    #[serde(default)]
    pub force_approval: bool,
    /// Fingerprint of the last failure and how many times in a row it repeated (cycle detection).
    #[serde(default)]
    pub error_fp: Option<String>,
    #[serde(default)]
    pub same_error: u32,
    /// Commit holding this step's changes (git runs).
    #[serde(default)]
    pub commit: Option<String>,
    /// Step numbers (`n`) that must be Done before this one may start. Steps whose dependencies
    /// are all Done form a wave and run concurrently (see `TaskRunner::with_max_parallel`).
    #[serde(default)]
    pub depends_on: Vec<u32>,
    /// Planner-assigned group label (wave grouping hint).
    #[serde(default)]
    pub group: Option<String>,
    /// Relative path in the run's cwd the step may write `{"status":"failed","reason":...}` to,
    /// declaring failure even when validation passes.
    #[serde(default)]
    pub status_file: Option<String>,
    /// Verdict of the post-step test command: passed | failed | skipped | not_configured.
    #[serde(default)]
    pub verification: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Planning,
    Running,
    Done,
    Failed,
    /// Stopped at an approval gate that was denied, paused on request, waiting on input or
    /// interrupted by a crash; `resume` continues.
    Paused,
    /// Cancelled on request; open steps are marked cancelled and the run cannot resume.
    Cancelled,
}

/// A run-control request, delivered through `<id>.ctl` so any process can steer a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Cancel,
    Pause,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskState {
    pub id: String,
    pub spec: TaskSpec,
    pub status: TaskStatus,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub replans: u32,
    #[serde(default)]
    pub error: Option<String>,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    /// Worktree/branch/commits when the run is git-coordinated.
    #[serde(default)]
    pub git: Option<GitState>,
    /// Set on per-step clones of a parallel wave: they must not write the shared state file.
    #[serde(skip)]
    pub no_save: bool,
}

impl TaskState {
    pub fn summary(&self) -> String {
        let done = self
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        let verified = self
            .steps
            .iter()
            .filter(|s| s.verification.as_deref() == Some("passed"))
            .count();
        let ver = if self.steps.iter().any(|s| s.verification.is_some()) {
            format!(", {verified} verified")
        } else {
            String::new()
        };
        format!(
            "{} [{:?}] {}/{} steps done{ver}{}",
            self.id,
            self.status,
            done,
            self.steps.len(),
            self.error
                .as_ref()
                .map(|e| format!(" - {e}"))
                .unwrap_or_default()
        )
    }
}

type Progress = Arc<dyn Fn(&str) + Send + Sync>;
/// Approval gate: given the step about to run, resolves to whether it may proceed.
pub type ApprovalFn = Arc<dyn Fn(Step) -> futures::future::BoxFuture<'static, bool> + Send + Sync>;

/// Receives milestone notifications (title, body, is_failure).
pub type NotifyFn = Arc<dyn Fn(&str, &str, bool) + Send + Sync>;

pub struct TaskRunner {
    runner: Arc<dyn AgentRunner>,
    dir: PathBuf,
    progress: Option<Progress>,
    cmd_timeout: Duration,
    approval: Option<ApprovalFn>,
    max_parallel: usize,
    /// argv run (no shell) in the work directory after every step.
    test_command: Option<Vec<String>>,
    require_verification: bool,
    no_test: bool,
    /// Per-attempt limit on an agent turn.
    step_timeout: Option<Duration>,
    cancel: CancelToken,
    notify: Option<NotifyFn>,
    limits: Limits,
    /// Tokens the steps of this runner's runs have spent.
    tokens_used: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Debug, Deserialize)]
struct PlanStep {
    title: String,
    instructions: String,
    validate: Option<String>,
    #[serde(default)]
    requires_approval: bool,
    #[serde(default)]
    force_approval: bool,
    /// 1-based step numbers within this plan.
    #[serde(default)]
    depends_on: Option<Vec<u32>>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    status_file: Option<String>,
}

/// Outcome of running one step.
enum StepResult {
    Passed,
    /// Attempts used up (or a loop was detected): the plan may be regenerated.
    Exhausted,
    /// Approval was denied (or the step asked for input): the run pauses.
    Paused(String),
    /// A cancel or pause request arrived mid-step.
    Interrupted(Control),
    /// Unrecoverable (e.g. a force_approval gate with no approver): fail without replanning.
    Abort(String),
}

fn mask_volatile(s: &str) -> String {
    use std::sync::OnceLock;
    static RES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            (
                r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?Z?",
                "<ts>",
            ),
            (r"0x[0-9a-fA-F]+", "<hex>"),
            (r"\b\d+(\.\d+)?\s?(ms|s|secs?|seconds?)\b", "<dur>"),
            (r"(?i)\b(port|pid) \d+", "$1 <n>"),
        ]
        .into_iter()
        .map(|(r, to)| (regex::Regex::new(r).unwrap(), to))
        .collect()
    });
    let mut out = s.to_string();
    for (re, to) in res {
        out = re.replace_all(&out, *to).into_owned();
    }
    out
}

/// Identity of a failure for loop detection: FAILED/ERROR summary lines when present, else the
/// first lines; volatile bits (timestamps, hex, durations, ports, pids) are masked, bare digit
/// runs are not (`assert 3 == 0` and `assert 1 == 0` differ).
pub fn error_fingerprint(text: &str) -> String {
    let marked: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("FAILED") || l.contains("ERROR"))
        .take(10)
        .collect();
    let lines: Vec<&str> = if marked.is_empty() {
        text.lines().take(5).collect()
    } else {
        marked
    };
    let joined = lines.join(" ");
    mask_volatile(&joined)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Pull a JSON value out of LLM text: whole text, a ```fenced``` block, or the outermost braces.
fn extract_json(text: &str) -> Option<Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Some(v);
    }
    if let Some(start) = t.find("```") {
        let after = &t[start + 3..];
        let after = after.split_once('\n').map(|x| x.1).unwrap_or(after);
        if let Some(end) = after.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(after[..end].trim()) {
                return Some(v);
            }
        }
    }
    for (o, c) in [('{', '}'), ('[', ']')] {
        if let (Some(a), Some(b)) = (t.find(o), t.rfind(c)) {
            if a < b {
                if let Ok(v) = serde_json::from_str::<Value>(&t[a..=b]) {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn parse_plan(text: &str) -> Result<Vec<PlanStep>> {
    let v = extract_json(text).ok_or_else(|| anyhow!("plan is not valid JSON"))?;
    let arr = match &v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o
            .get("steps")
            .and_then(|s| s.as_array())
            .cloned()
            .ok_or_else(|| anyhow!("plan JSON has no `steps` array"))?,
        _ => bail!("plan JSON must be an object or array"),
    };
    let mut out = vec![];
    for (i, s) in arr.iter().enumerate() {
        let step = match s {
            Value::String(t) => PlanStep {
                title: clip_title(t),
                instructions: t.clone(),
                validate: None,
                requires_approval: false,
                force_approval: false,
                depends_on: None,
                group: None,
                status_file: None,
            },
            Value::Object(o) => {
                let get = |k: &[&str]| {
                    k.iter()
                        .find_map(|k| o.get(*k)?.as_str().map(str::to_string))
                };
                let instructions = get(&["instructions", "description", "prompt", "details"])
                    .or_else(|| get(&["title", "name"]))
                    .ok_or_else(|| anyhow!("step {} has no instructions", i + 1))?;
                let title = get(&["title", "name"]).unwrap_or_else(|| clip_title(&instructions));
                let validate = get(&["validate", "validation", "validation_command"])
                    .filter(|v| !v.trim().is_empty());
                let flag = |k: &str| o.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
                PlanStep {
                    title,
                    instructions,
                    validate,
                    requires_approval: flag("requires_approval"),
                    force_approval: flag("force_approval"),
                    depends_on: o
                        .get("depends_on")
                        .or_else(|| o.get("depends"))
                        .and_then(|d| d.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| {
                                    x.as_u64()
                                        .or_else(|| x.as_str().and_then(|t| t.trim().parse().ok()))
                                })
                                .map(|x| x as u32)
                                .collect()
                        }),
                    group: get(&["group", "wave"]).filter(|g| !g.trim().is_empty()),
                    status_file: get(&["status_file"]).filter(|g| !g.trim().is_empty()),
                }
            }
            _ => bail!("step {} has an unsupported shape", i + 1),
        };
        if !step.instructions.trim().is_empty() {
            out.push(step);
        }
    }
    if out.is_empty() {
        bail!("plan has no steps");
    }
    Ok(out)
}

/// Make the plan's dependency lists valid: drop self/forward/out-of-range references; a plan
/// with no dependency or group information at all runs strictly in order (each step waits for the
/// previous one); a step that depends on any member of an earlier group also waits for that
/// group's lower-numbered members, so a wave is never entered half finished.
fn normalize_deps(plan: &mut [PlanStep]) {
    let any = plan
        .iter()
        .any(|p| p.depends_on.is_some() || p.group.is_some());
    if !any {
        for (i, p) in plan.iter_mut().enumerate() {
            p.depends_on = Some(if i == 0 { vec![] } else { vec![i as u32] });
        }
        return;
    }
    let groups: Vec<Option<String>> = plan.iter().map(|p| p.group.clone()).collect();
    for i in 0..plan.len() {
        let me = i as u32 + 1;
        let mut deps: Vec<u32> = plan[i]
            .depends_on
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| *d >= 1 && *d < me)
            .collect();
        for d in deps.clone() {
            let Some(g) = groups[(d - 1) as usize].clone() else {
                continue;
            };
            if groups[i].as_ref() == Some(&g) {
                continue;
            }
            for (j, gj) in groups.iter().enumerate().take(d as usize) {
                if gj.as_ref() == Some(&g) {
                    deps.push(j as u32 + 1);
                }
            }
        }
        deps.sort_unstable();
        deps.dedup();
        plan[i].depends_on = Some(deps);
    }
}

/// How many steps of a wave may run at once: the configured `taskrunner.max_parallel_steps`
/// clamped by a memory-derived ceiling (one slot per ~1.5 GB free, never below 3).
pub fn parallel_cap(configured: usize) -> usize {
    let mem_ceiling = crate::runs::free_memory_mb()
        .map(|mb| (mb / 1536) as usize)
        .unwrap_or(3)
        .max(3);
    configured.clamp(1, mem_ceiling.max(1))
}

/// `[taskrunner] max_parallel_steps` from config.toml (default 1: sequential).
pub fn configured_parallel() -> usize {
    std::fs::read_to_string(crate::paths::config_file())
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("taskrunner")?.get("max_parallel_steps")?.as_integer())
        .map(|n| n.max(1) as usize)
        .unwrap_or(1)
}

fn taskrunner_table() -> Option<toml::Table> {
    std::fs::read_to_string(crate::paths::config_file())
        .ok()?
        .parse::<toml::Table>()
        .ok()?
        .get("taskrunner")?
        .as_table()
        .cloned()
}

/// `[taskrunner] test_command` (an argv array; a string is split on whitespace).
pub fn configured_test_command() -> Option<Vec<String>> {
    let v = taskrunner_table()?.get("test_command")?.clone();
    let argv: Vec<String> = match v {
        toml::Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        toml::Value::String(s) => s.split_whitespace().map(String::from).collect(),
        _ => vec![],
    };
    (!argv.is_empty()).then_some(argv)
}

/// `[taskrunner] require_verification`.
pub fn configured_require_verification() -> bool {
    taskrunner_table()
        .and_then(|t| t.get("require_verification")?.as_bool())
        .unwrap_or(false)
}

/// Run-level safety bounds (`[taskrunner]` keys of the same names).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// 0 = unlimited.
    pub token_budget: u64,
    pub run_timeout: Option<Duration>,
    pub stall: Option<Duration>,
    pub max_total_steps: usize,
    pub max_concurrent_runs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            token_budget: 0,
            run_timeout: None,
            stall: Some(Duration::from_secs(1800)),
            max_total_steps: 50,
            max_concurrent_runs: 3,
        }
    }
}

/// Limits from `[taskrunner]` in config.toml (defaults when absent).
pub fn configured_limits() -> Limits {
    let mut l = Limits::default();
    if let Some(t) = taskrunner_table() {
        let n = |k: &str| {
            t.get(k)
                .and_then(|v| v.as_integer())
                .map(|v| v.max(0) as u64)
        };
        if let Some(v) = n("token_budget") {
            l.token_budget = v;
        }
        if let Some(v) = n("run_timeout_secs") {
            l.run_timeout = (v > 0).then(|| Duration::from_secs(v));
        }
        if let Some(v) = n("stall_secs") {
            l.stall = (v > 0).then(|| Duration::from_secs(v));
        }
        if let Some(v) = n("max_total_steps") {
            l.max_total_steps = v.max(1) as usize;
        }
        if let Some(v) = n("max_concurrent_runs") {
            l.max_concurrent_runs = v.max(1) as usize;
        }
    }
    l
}

/// Runs started in the background by this process that are still driving.
static ACTIVE_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether `program` can be started: a path that exists, or a name found on `PATH`.
fn program_exists(program: &str, cwd: &Path) -> bool {
    if program.contains('/') {
        let p = Path::new(program);
        return if p.is_absolute() {
            p.is_file()
        } else {
            cwd.join(p).is_file()
        };
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| d.join(program).is_file()))
        .unwrap_or(false)
}

/// A question the step ended on: a final `[OPTIONS: a | b]` trailer. Returns the text before it.
pub fn needs_input(reply: &str) -> Option<String> {
    let t = reply.trim_end();
    let i = t.rfind("[OPTIONS:")?;
    if !t[i..].ends_with(']') {
        return None;
    }
    let q = t[..i].trim();
    let q: String = if q.is_empty() {
        t[i..].to_string()
    } else {
        q.chars()
            .rev()
            .take(300)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    };
    Some(q)
}

/// A step's declared failure: `<cwd>/<rel>` holds `{"status":"failed","reason":...}`. The path
/// must be relative, free of `..`, and resolve inside the cwd (symlinks included).
fn declared_failure(cwd: &Path, rel: &str) -> Option<String> {
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let full = cwd.join(p);
    let canon = full.canonicalize().ok()?;
    if !canon.starts_with(cwd.canonicalize().ok()?) {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(canon).ok()?).ok()?;
    if v.get("status").and_then(|s| s.as_str()) == Some("failed") {
        let why = v
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("no reason given");
        return Some(format!("step declared failure in {rel}: {why}"));
    }
    None
}

fn clip_title(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    line.chars().take(60).collect()
}

fn tail(s: &str, n: usize) -> String {
    let c: Vec<char> = s.trim().chars().collect();
    if c.len() <= n {
        c.into_iter().collect()
    } else {
        format!("...{}", c[c.len() - n..].iter().collect::<String>())
    }
}

/// Parse a judge reply: first non-empty line starting with PASS (case-insens) passes.
fn judge_verdict(reply: &str) -> (bool, String) {
    let first = reply
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let up = first.to_uppercase();
    if up.starts_with("PASS") {
        (true, String::new())
    } else {
        let reason = first
            .trim_start_matches(|c: char| c.is_alphabetic())
            .trim_start_matches([':', '-', ' '])
            .to_string();
        let reason = if reason.is_empty() {
            reply.trim().to_string()
        } else {
            reason
        };
        (false, reason)
    }
}

impl TaskRunner {
    pub fn new(runner: Arc<dyn AgentRunner>, dir: impl Into<PathBuf>) -> Self {
        Self {
            runner,
            dir: dir.into(),
            progress: None,
            cmd_timeout: Duration::from_secs(900),
            approval: None,
            max_parallel: configured_parallel(),
            test_command: configured_test_command(),
            require_verification: configured_require_verification(),
            no_test: false,
            step_timeout: None,
            cancel: CancelToken::new(),
            notify: None,
            limits: configured_limits(),
            tokens_used: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }
    /// Override the run-level bounds (token budget, wall clock, stall watchdog, step cap).
    pub fn with_limits(mut self, l: Limits) -> Self {
        self.limits = l;
        self
    }
    pub fn tokens_used(&self) -> u64 {
        self.tokens_used.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Why the run must stop now (token budget spent), if it must.
    fn budget_exceeded(&self) -> Option<String> {
        let b = self.limits.token_budget;
        let used = self.tokens_used();
        (b > 0 && used >= b).then(|| format!("Error: Token budget exceeded ({used} used of {b})"))
    }

    /// Wait for `fut`, cancelling the session's turn when it shows no activity (its transcript
    /// file is not written) for `limits.stall`; warns at half that. The turn then fails and the
    /// step's retry budget applies.
    async fn watched<T>(
        &self,
        session: &str,
        fut: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let Some(stall) = self.limits.stall else {
            return fut.await;
        };
        let path = crate::paths::sessions_dir().join(format!("{session}.jsonl"));
        let started = std::time::Instant::now();
        let mut last = started;
        let mut last_mtime = None;
        let mut warned = false;
        let mut tick = tokio::time::interval(
            (stall / 10).clamp(Duration::from_millis(20), Duration::from_secs(5)),
        );
        tokio::pin!(fut);
        loop {
            tokio::select! {
                r = &mut fut => return r,
                _ = tick.tick() => {
                    let m = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                    if m != last_mtime {
                        last_mtime = m;
                        last = std::time::Instant::now();
                        warned = false;
                    }
                    let idle = last.elapsed();
                    if idle >= stall {
                        self.runner.cancel_session(session);
                        self.tell("Watchdog: cancelling stalled task", &format!("no activity for {}s", idle.as_secs()), true);
                        return Err(anyhow!("Watchdog: cancelling stalled task (no activity for {}s)", idle.as_secs()));
                    }
                    if idle >= stall / 2 && !warned {
                        warned = true;
                        self.tell("Warning: Task may be stalled", &format!("no activity for {}s", idle.as_secs()), false);
                    }
                }
            }
        }
    }
    /// Command (argv, no shell) run in the work directory after each step; exit 0 verifies it.
    pub fn with_test_command(mut self, argv: Option<Vec<String>>) -> Self {
        self.test_command = argv.filter(|a| !a.is_empty());
        self
    }
    pub fn with_require_verification(mut self, on: bool) -> Self {
        self.require_verification = on;
        self
    }
    /// Skip the test command (`--no-test`).
    pub fn with_no_test(mut self, on: bool) -> Self {
        self.no_test = on;
        self
    }
    /// Limit one agent turn of a step (`--timeout`).
    pub fn with_step_timeout(mut self, d: Option<Duration>) -> Self {
        self.step_timeout = d;
        self
    }
    /// A token that cancels the run (Ctrl-C handler, gateway shutdown).
    pub fn with_cancel(mut self, t: CancelToken) -> Self {
        self.cancel = t;
        self
    }
    /// Milestone notifications (started, plan ready, step done/failed, replan, completed).
    pub fn with_notify(mut self, f: NotifyFn) -> Self {
        self.notify = Some(f);
        self
    }
    fn tell(&self, title: &str, body: &str, failure: bool) {
        if let Some(n) = &self.notify {
            n(title, body, failure);
        }
    }
    /// Run independent steps of a wave concurrently, up to `n` at once (clamped by
    /// [`parallel_cap`]). Git-coordinated runs stay sequential: parallel steps would interleave
    /// commits in the one worktree.
    pub fn with_max_parallel(mut self, n: usize) -> Self {
        self.max_parallel = n.max(1);
        self
    }
    pub fn default_location(runner: Arc<dyn AgentRunner>) -> Self {
        Self::new(runner, crate::paths::tasks_dir())
    }
    pub fn with_progress(mut self, f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }
    pub fn with_command_timeout(mut self, d: Duration) -> Self {
        self.cmd_timeout = d;
        self
    }

    /// Attach an approval gate for steps marked `requires_approval` / `force_approval`.
    pub fn with_approval(mut self, f: ApprovalFn) -> Self {
        self.approval = Some(f);
        self
    }

    /// Directory the agent works in: the git worktree when coordinated, else the spec's cwd.
    fn exec_cwd(st: &TaskState) -> PathBuf {
        match &st.git {
            Some(g) => g.exec_dir(&st.spec.cwd),
            None => st.spec.cwd.clone(),
        }
    }

    fn say(&self, m: &str) {
        tracing::info!("{m}");
        if let Some(p) = &self.progress {
            p(m);
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
    fn save(&self, st: &mut TaskState) -> Result<()> {
        st.updated = Utc::now();
        if st.no_save {
            return Ok(());
        }
        atomic_write(
            &self.path(&st.id),
            serde_json::to_string_pretty(st)?.as_bytes(),
        )
    }

    pub fn status(&self, id: &str) -> Result<TaskState> {
        let exact = self.path(id);
        let path = if exact.exists() {
            exact
        } else {
            let mut hits: Vec<PathBuf> = std::fs::read_dir(&self.dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .filter(|p| {
                    p.file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.starts_with(id))
                })
                .collect();
            match hits.len() {
                0 => bail!("no such task '{id}'"),
                1 => hits.remove(0),
                _ => bail!("task id '{id}' is ambiguous"),
            }
        };
        serde_json::from_str(&std::fs::read_to_string(&path)?)
            .with_context(|| format!("parse {}", path.display()))
    }

    pub fn list(&self) -> Result<Vec<TaskState>> {
        let mut v: Vec<TaskState> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
            .collect();
        v.sort_by_key(|s| s.created);
        Ok(v)
    }

    pub async fn run_file(&self, path: &Path) -> Result<TaskState> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let cwd = std::env::current_dir()?;
        let spec = TaskSpec::parse(&text, path.extension().is_some_and(|e| e == "json"), &cwd)?;
        self.run(spec).await
    }

    /// Plan and execute a new task to completion (or failure). The final state is returned
    /// (not an Err) even if the task failed; Err means infrastructure problems (I/O).
    pub async fn run(&self, spec: TaskSpec) -> Result<TaskState> {
        let now = Utc::now();
        let mut st = TaskState {
            id: format!("task-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            spec,
            status: TaskStatus::Planning,
            steps: vec![],
            replans: 0,
            error: None,
            created: now,
            updated: now,
            git: None,
            no_save: false,
        };
        let _run_lock = self.run_lock(&st.id)?;
        self.save(&mut st)?;
        self.drive(&mut st).await?;
        Ok(st)
    }

    /// Start `spec` in the background and return its run id at once. Refused when the
    /// process already drives `limits.max_concurrent_runs` background runs. `on_done` receives
    /// the final state (done, failed, paused or cancelled) once the driver returns.
    #[allow(clippy::type_complexity)]
    pub fn start(
        self: &Arc<Self>,
        spec: TaskSpec,
        on_done: Option<Box<dyn FnOnce(&TaskState) + Send>>,
    ) -> Result<String> {
        use std::sync::atomic::Ordering;
        let cap = self.limits.max_concurrent_runs.max(1);
        let prev = ACTIVE_RUNS.fetch_add(1, Ordering::SeqCst);
        if prev >= cap {
            ACTIVE_RUNS.fetch_sub(1, Ordering::SeqCst);
            bail!("task_run refused: {prev} background run(s) already in flight (limit {cap}); wait for one to finish or cancel it with task_cancel");
        }
        struct Slot;
        impl Drop for Slot {
            fn drop(&mut self) {
                ACTIVE_RUNS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let slot = Slot;
        let now = Utc::now();
        let mut st = TaskState {
            id: format!("task-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            spec,
            status: TaskStatus::Planning,
            steps: vec![],
            replans: 0,
            error: None,
            created: now,
            updated: now,
            git: None,
            no_save: false,
        };
        let lock = self.run_lock(&st.id)?;
        self.save(&mut st)?;
        let id = st.id.clone();
        let me = self.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _lock = lock;
            if let Err(e) = me.drive(&mut st).await {
                st.status = TaskStatus::Failed;
                st.error = Some(format!("{e:#}"));
                let _ = me.save(&mut st);
            }
            if let Some(f) = on_done {
                f(&st);
            }
        });
        Ok(id)
    }

    /// Exclusive right to drive task `id` (held until dropped). Fails when another process is
    /// already driving it: two drivers would both execute steps and clobber each other's
    /// checkpoint.
    fn run_lock(&self, id: &str) -> Result<crate::store::FileLock> {
        crate::store::FileLock::try_acquire(&self.dir.join(format!("{id}.run")))?
            .ok_or_else(|| anyhow!("task {id} is already being run by another process"))
    }

    /// Continue a checkpointed task: interrupted steps return to pending, finished steps are kept.
    pub async fn resume(&self, id: &str) -> Result<TaskState> {
        self.resume_with(id, false).await
    }

    /// Like [`resume`](Self::resume); `fresh` resets every step (except those a replan skipped)
    /// to pending with a new attempt budget and clears recorded results and verdicts.
    pub async fn resume_with(&self, id: &str, fresh: bool) -> Result<TaskState> {
        let found = self.status(id)?;
        let _run_lock = self.run_lock(&found.id)?;
        // Re-read under the lock: the previous driver may have just finished.
        let mut st = self.status(&found.id)?;
        if st.status == TaskStatus::Done {
            return Ok(st);
        }
        if st.status == TaskStatus::Cancelled {
            bail!("task {} was cancelled and cannot be resumed", st.id);
        }
        self.clear_control(&st.id);
        if fresh {
            for s in st
                .steps
                .iter_mut()
                .filter(|s| s.status != StepStatus::Skipped)
            {
                s.status = StepStatus::Pending;
                s.attempts = 0;
                s.result = None;
                s.last_error = None;
                s.error_fp = None;
                s.same_error = 0;
                s.verification = None;
                s.commit = None;
            }
        }
        for s in st.steps.iter_mut() {
            if matches!(s.status, StepStatus::Running | StepStatus::Cancelled) {
                s.status = StepStatus::Pending;
            }
        }
        // A Failed task resumes by retrying its failed step with a fresh attempt budget.
        if st.status == TaskStatus::Failed {
            // Earlier Failed steps are history from replans; only the last one is current.
            if let Some(s) = st
                .steps
                .iter_mut()
                .rev()
                .find(|s| s.status == StepStatus::Failed)
            {
                s.status = StepStatus::Pending;
                s.attempts = 0;
                s.error_fp = None;
                s.same_error = 0;
            }
        }
        st.status = if st.steps.is_empty() {
            TaskStatus::Planning
        } else {
            TaskStatus::Running
        };
        st.error = None;
        self.save(&mut st)?;
        self.drive(&mut st).await?;
        Ok(st)
    }

    // ---- run control -----------------------------------------------------------------------

    fn ctl_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.ctl"))
    }

    fn read_control(&self, id: &str) -> Option<Control> {
        match std::fs::read_to_string(self.ctl_path(id)).ok()?.trim() {
            "cancel" => Some(Control::Cancel),
            "pause" => Some(Control::Pause),
            _ => None,
        }
    }

    fn clear_control(&self, id: &str) {
        let _ = std::fs::remove_file(self.ctl_path(id));
    }

    /// A pending cancel/pause request for run `id` (this process's token counts as a cancel).
    fn interrupted(&self, id: &str) -> Option<Control> {
        if self.cancel.is_cancelled() {
            return Some(Control::Cancel);
        }
        self.read_control(id)
    }

    /// Ask run `id` (driven by any process) to cancel or pause. A run nobody is driving settles
    /// at once; a live driver notices at its next step boundary or within about a second of an
    /// agent turn, cancels the turn and records the new state.
    pub fn request(&self, id: &str, c: Control) -> Result<TaskState> {
        let st = self.status(id)?;
        if matches!(
            st.status,
            TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled
        ) {
            bail!("task {} is already {:?}", st.id, st.status);
        }
        if c == Control::Pause && st.status == TaskStatus::Paused {
            bail!("task {} is already paused", st.id);
        }
        std::fs::create_dir_all(&self.dir)?;
        atomic_write(
            &self.ctl_path(&st.id),
            match c {
                Control::Cancel => "cancel",
                Control::Pause => "pause",
            }
            .as_bytes(),
        )?;
        self.settle_one(&st.id)?;
        self.status(&st.id)
    }

    fn apply_control(&self, st: &mut TaskState, c: Control) -> Result<()> {
        match c {
            Control::Cancel => {
                for s in st.steps.iter_mut() {
                    if matches!(s.status, StepStatus::Pending | StepStatus::Running) {
                        s.status = StepStatus::Cancelled;
                    }
                }
                st.status = TaskStatus::Cancelled;
                st.error = Some("cancelled on request".into());
            }
            Control::Pause => {
                for s in st.steps.iter_mut() {
                    if s.status == StepStatus::Running {
                        s.status = StepStatus::Pending;
                    }
                }
                st.status = TaskStatus::Paused;
                st.error = Some("paused on request; `task resume` continues".into());
            }
        }
        self.save(st)?;
        self.clear_control(&st.id);
        self.say(&format!("task {} {:?}", st.id, st.status));
        self.tell(
            &format!(
                "Task {}",
                if c == Control::Cancel {
                    "cancelled"
                } else {
                    "paused"
                }
            ),
            &st.summary(),
            false,
        );
        Ok(())
    }

    /// Settle a run whose driver is gone (crash, kill, Ctrl-C) or that has a request waiting:
    /// running becomes paused with the in-progress step back to pending and its attempt refunded,
    /// planning becomes failed, a requested cancel becomes cancelled with open steps cancelled.
    /// Returns whether anything changed. A run another process still drives is left alone.
    fn settle_one(&self, id: &str) -> Result<bool> {
        let Some(_lock) = crate::store::FileLock::try_acquire(&self.dir.join(format!("{id}.run")))?
        else {
            return Ok(false);
        };
        let mut st = self.status(id)?;
        let ctl = self.read_control(id);
        let changed = match (st.status, ctl) {
            (
                TaskStatus::Running | TaskStatus::Planning | TaskStatus::Paused,
                Some(Control::Cancel),
            ) => {
                self.apply_control(&mut st, Control::Cancel)?;
                return Ok(true);
            }
            (TaskStatus::Paused, _) => false,
            (TaskStatus::Planning, _) => {
                st.status = TaskStatus::Failed;
                st.error = Some("planning was interrupted".into());
                true
            }
            (TaskStatus::Running, _) => {
                for s in st
                    .steps
                    .iter_mut()
                    .filter(|s| s.status == StepStatus::Running)
                {
                    s.status = StepStatus::Pending;
                    s.attempts = s.attempts.saturating_sub(1);
                }
                st.status = TaskStatus::Paused;
                st.error = Some("interrupted; `task resume` continues".into());
                true
            }
            _ => false,
        };
        if changed {
            self.save(&mut st)?;
        }
        self.clear_control(id);
        Ok(changed)
    }

    /// Settle every run whose driver is gone. Call once at startup (CLI task commands, gateway).
    pub fn settle_stale(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        for st in self.list()? {
            if matches!(
                st.status,
                TaskStatus::Running | TaskStatus::Planning | TaskStatus::Paused
            ) && self.settle_one(&st.id).unwrap_or(false)
            {
                out.push(st.id);
            }
        }
        Ok(out)
    }

    /// Run `fut`, but stop waiting (and cancel the session's turn) when a cancel or pause is
    /// requested.
    async fn guarded<T>(
        &self,
        id: &str,
        session: &str,
        fut: impl std::future::Future<Output = T>,
    ) -> std::result::Result<T, Control> {
        tokio::pin!(fut);
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                biased;
                r = &mut fut => return Ok(r),
                _ = self.cancel.cancelled() => {
                    self.runner.cancel_session(session);
                    return Err(Control::Cancel);
                }
                _ = tick.tick() => {
                    if let Some(c) = self.read_control(id) {
                        self.runner.cancel_session(session);
                        return Err(c);
                    }
                }
            }
        }
    }

    /// Verification must be possible before step 1 when it is required; a configured command
    /// needs an existing work directory and a startable program.
    fn verification_precheck(&self, st: &TaskState) -> Option<String> {
        let none = self.no_test || self.test_command.is_none();
        if self.require_verification && none {
            return Some(
                "verification is required (taskrunner.require_verification) but no test command \
                 will run; set taskrunner.test_command or drop --no-test"
                    .into(),
            );
        }
        if self.no_test {
            return None;
        }
        let argv = self.test_command.as_ref()?;
        let cwd = Self::exec_cwd(st);
        if !cwd.is_dir() {
            return Some(format!("work directory {} does not exist", cwd.display()));
        }
        if !program_exists(&argv[0], &cwd) {
            return Some(format!("test command program '{}' was not found", argv[0]));
        }
        None
    }

    /// Run the test command after a step; sets the step's verdict.
    async fn verify_step(&self, st: &mut TaskState, idx: usize, cwd: &Path) -> Result<(), String> {
        let (verdict, res) = if self.no_test {
            ("skipped", Ok(()))
        } else if let Some(argv) = &self.test_command {
            match self.run_argv(argv, cwd).await {
                Ok(()) => ("passed", Ok(())),
                Err(e) => ("failed", Err(e)),
            }
        } else {
            ("not_configured", Ok(()))
        };
        st.steps[idx].verification = Some(verdict.into());
        res
    }

    async fn run_argv(&self, argv: &[String], cwd: &Path) -> Result<(), String> {
        let mut c = tokio::process::Command::new(&argv[0]);
        crate::sandbox::scrub_credentials(&mut c);
        let fut = c
            .args(&argv[1..])
            .current_dir(cwd)
            .kill_on_drop(true)
            .output();
        let shown = argv.join(" ");
        match tokio::time::timeout(self.cmd_timeout, fut).await {
            Err(_) => Err(format!("test command `{shown}` timed out")),
            Ok(Err(e)) => Err(format!("test command `{shown}` could not run: {e}")),
            Ok(Ok(o)) if o.status.success() => Ok(()),
            Ok(Ok(o)) => {
                let mut text = String::from_utf8_lossy(&o.stdout).to_string();
                text.push_str(&String::from_utf8_lossy(&o.stderr));
                Err(format!(
                    "test command `{shown}` exited {}:\n{}",
                    o.status.code().unwrap_or(-1),
                    tail(&text, 1500)
                ))
            }
        }
    }

    /// Checkpoint for humans (and for a resumed agent): one line per step with a status icon,
    /// written beside the run state and, outside git-coordinated runs, as `TASK_PROGRESS.md` in
    /// the work directory.
    fn write_progress(&self, st: &TaskState) {
        let icon = |s: &Step| match s.status {
            StepStatus::Done => "[x] Passed",
            StepStatus::Failed => "[!] Failed",
            StepStatus::Running => "[~] Running",
            StepStatus::Pending => "[ ] Pending",
            StepStatus::Skipped => "[-] Skipped",
            StepStatus::Cancelled => "[/] Cancelled",
        };
        let mut md = format!(
            "# Task progress\n\n{}\n\nStatus: {:?}\n",
            st.spec
                .title
                .clone()
                .unwrap_or_else(|| clip_title(&st.spec.goal)),
            st.status
        );
        if let Some(g) = &st.git {
            md.push_str(&format!("Branch: {}\n", g.branch));
        }
        md.push('\n');
        for s in &st.steps {
            md.push_str(&format!("- {} - step {}: {}", icon(s), s.n, s.title));
            if let Some(v) = &s.verification {
                md.push_str(&format!(" (verification: {v})"));
            }
            md.push('\n');
        }
        if let Some(e) = &st.error {
            md.push_str(&format!("\nNote: {e}\n"));
        }
        let _ = atomic_write(
            &self.dir.join(format!("{}.progress.md", st.id)),
            md.as_bytes(),
        );
        if st.git.is_none() && st.spec.cwd.is_dir() {
            let _ = atomic_write(&st.spec.cwd.join("TASK_PROGRESS.md"), md.as_bytes());
        }
    }

    /// Set up git coordination, run the plan, then release the worktree (the branch stays).
    async fn drive(&self, st: &mut TaskState) -> Result<()> {
        if let Some(g) = &st.git {
            // A resumed git run must still own its worktree; otherwise fail closed.
            if let Err(e) = g.ensure().await {
                st.status = TaskStatus::Failed;
                st.error = Some(format!("git worktree unavailable: {e:#}"));
                self.save(st)?;
                return Ok(());
            }
        } else if st.spec.git != Some(false) && st.steps.is_empty() {
            match GitState::init(&st.spec.cwd, &st.id, &self.dir.join("worktrees")).await {
                Ok(Some(g)) => {
                    self.say(&format!("git: working on branch {}", g.branch));
                    st.git = Some(g);
                    self.save(st)?;
                }
                Ok(None) => {}
                // Non-fatal: continue without git coordination.
                Err(e) => self.say(&format!("git coordination unavailable: {e:#}")),
            }
        }
        let res = self.drive_inner(st).await;
        if matches!(st.status, TaskStatus::Done | TaskStatus::Failed) {
            if let Some(g) = &st.git {
                if let Err(e) = g.cleanup().await {
                    self.say(&format!("worktree cleanup failed: {e:#}"));
                }
            }
        }
        res
    }

    /// End the run as failed with `why`; open steps stay as they are (a later `resume` can retry).
    fn stop_run(&self, st: &mut TaskState, why: String) -> Result<()> {
        for s in st
            .steps
            .iter_mut()
            .filter(|s| s.status == StepStatus::Running)
        {
            s.status = StepStatus::Pending;
            s.attempts = s.attempts.saturating_sub(1);
        }
        st.status = TaskStatus::Failed;
        st.error = Some(why.clone());
        self.save(st)?;
        self.write_progress(st);
        self.tell("Task stopped", &why, true);
        Ok(())
    }

    async fn drive_inner(&self, st: &mut TaskState) -> Result<()> {
        if let Some(why) = self.verification_precheck(st) {
            st.status = TaskStatus::Failed;
            st.error = Some(why);
            self.save(st)?;
            self.tell(
                "Task failed to start",
                st.error.as_deref().unwrap_or(""),
                true,
            );
            return Ok(());
        }
        if st.steps.is_empty() {
            self.tell(
                "Task started",
                &format!(
                    "{}\nwork dir: {}",
                    clip_title(&st.spec.goal),
                    Self::exec_cwd(st).display()
                ),
                false,
            );
            st.status = TaskStatus::Planning;
            self.save(st)?;
            let plan = self.plan(st, None).await;
            match plan {
                Ok(p) => st.steps = self.make_steps(&st.id, 1, p),
                Err(e) => {
                    st.status = TaskStatus::Failed;
                    st.error = Some(format!("planning failed: {e:#}"));
                    self.save(st)?;
                    return Ok(());
                }
            }
            self.say(&format!("planned {} step(s)", st.steps.len()));
            self.tell(
                "Plan ready",
                &st.steps
                    .iter()
                    .map(|s| format!("{}. {}", s.n, s.title))
                    .collect::<Vec<_>>()
                    .join("\n"),
                false,
            );
        }
        st.status = TaskStatus::Running;
        self.save(st)?;
        let mut last_parallel = false;
        let run_started = std::time::Instant::now();
        'outer: loop {
            if let Some(c) = self.interrupted(&st.id) {
                self.apply_control(st, c)?;
                self.write_progress(st);
                return Ok(());
            }
            if let Some(why) = self.budget_exceeded() {
                self.stop_run(st, why)?;
                return Ok(());
            }
            if let Some(limit) = self.limits.run_timeout {
                if run_started.elapsed() >= limit {
                    self.stop_run(
                        st,
                        format!("Error: run timed out after {}s", limit.as_secs()),
                    )?;
                    return Ok(());
                }
            }
            if !st.steps.iter().any(|s| s.status == StepStatus::Pending) {
                break;
            }
            let ready = Self::ready_steps(st);
            if ready.is_empty() {
                let idx = st
                    .steps
                    .iter()
                    .position(|s| s.status == StepStatus::Pending)
                    .unwrap_or(0);
                st.status = TaskStatus::Failed;
                st.error = Some(format!(
                    "step {} ('{}') can never start: its dependencies did not complete",
                    st.steps[idx].n, st.steps[idx].title
                ));
                self.save(st)?;
                return Ok(());
            }
            let cap = if st.git.is_some() {
                1
            } else {
                parallel_cap(self.max_parallel)
            };
            last_parallel = ready.len() > 1 && cap > 1;
            let results: Vec<(usize, StepResult)> = if ready.len() > 1 && cap > 1 {
                self.run_wave(st, &ready, cap).await?
            } else {
                vec![(ready[0], self.run_step(st, ready[0]).await?)]
            };
            for (idx, res) in results {
                match res {
                    StepResult::Passed => {
                        let (n, total) = (st.steps[idx].n, st.steps.len());
                        self.tell(
                            &format!("Done: Task {n}/{total}"),
                            &st.steps[idx].title,
                            false,
                        );
                        self.write_progress(st);
                        continue;
                    }
                    StepResult::Interrupted(c) => {
                        self.apply_control(st, c)?;
                        self.write_progress(st);
                        return Ok(());
                    }
                    StepResult::Paused(why) => {
                        st.steps[idx].status = StepStatus::Pending;
                        st.steps[idx].attempts = 0;
                        st.status = TaskStatus::Paused;
                        st.error = Some(why);
                        self.save(st)?;
                        self.write_progress(st);
                        self.tell("Task paused", st.error.as_deref().unwrap_or(""), false);
                        return Ok(());
                    }
                    StepResult::Abort(why) => {
                        st.steps[idx].status = StepStatus::Failed;
                        st.status = TaskStatus::Failed;
                        st.error = Some(why);
                        self.save(st)?;
                        return Ok(());
                    }
                    StepResult::Exhausted => {}
                }
                // Retries exhausted.
                let (n, total) = (st.steps[idx].n, st.steps.len());
                self.tell(
                    &format!("Error: Task {n}/{total} failed"),
                    &tail(st.steps[idx].last_error.as_deref().unwrap_or(""), 400),
                    true,
                );
                if st.replans < st.spec.max_replans && st.steps.len() >= self.limits.max_total_steps
                {
                    self.say(&format!(
                        "replan blocked: the run already holds {} steps (limit {})",
                        st.steps.len(),
                        self.limits.max_total_steps
                    ));
                    self.tell(
                        "Replan blocked",
                        &format!("step limit {} reached", self.limits.max_total_steps),
                        true,
                    );
                } else if st.replans < st.spec.max_replans {
                    st.replans += 1;
                    let failure = st.steps[idx].last_error.clone().unwrap_or_default();
                    self.say(&format!(
                        "step {} failed; replanning ({}/{})",
                        st.steps[idx].n, st.replans, st.spec.max_replans
                    ));
                    self.tell(
                        &format!(
                            "Re-planning (attempt {}/{})",
                            st.replans, st.spec.max_replans
                        ),
                        "",
                        false,
                    );
                    match self.plan(st, Some((idx, failure))).await {
                        Ok(p) => {
                            let next = st.steps.iter().map(|s| s.n).max().unwrap_or(0) + 1;
                            // The still-pending tail is dropped (kept as skipped history); so is
                            // the failed step.
                            for s in st
                                .steps
                                .iter_mut()
                                .filter(|s| s.status == StepStatus::Pending)
                            {
                                s.status = StepStatus::Skipped;
                            }
                            let mut new = self.make_steps(&st.id, next, p);
                            st.steps.append(&mut new);
                            self.save(st)?;
                            continue 'outer;
                        }
                        Err(e) => {
                            st.status = TaskStatus::Failed;
                            st.error = Some(format!("replanning failed: {e:#}"));
                            self.save(st)?;
                            return Ok(());
                        }
                    }
                }
                st.status = TaskStatus::Failed;
                st.error = Some(format!(
                    "step {} ('{}') failed: {}",
                    st.steps[idx].n,
                    st.steps[idx].title,
                    st.steps[idx].last_error.clone().unwrap_or_default()
                ));
                self.save(st)?;
                return Ok(());
            }
        }
        // A parallel final wave never sees itself as "last", so the spec-level validation runs here.
        if last_parallel {
            if let Some(cmd) = st.spec.validate.clone() {
                if let Err(e) = self.run_command(&cmd, &Self::exec_cwd(st)).await {
                    st.status = TaskStatus::Failed;
                    st.error = Some(format!("final validation failed: {e}"));
                    self.save(st)?;
                    return Ok(());
                }
            }
        }
        st.status = TaskStatus::Done;
        self.save(st)?;
        self.write_progress(st);
        self.say("task complete");
        let passed = st
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        let failed = st
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Failed)
            .count();
        self.tell(
            "Task completed",
            &format!(
                "{passed} step(s) passed, {failed} failed; {} verified\nwork dir: {}{}",
                st.steps
                    .iter()
                    .filter(|s| s.verification.as_deref() == Some("passed"))
                    .count(),
                Self::exec_cwd(st).display(),
                st.git
                    .as_ref()
                    .map(|g| format!("\nbranch: {}", g.branch))
                    .unwrap_or_default()
            ),
            false,
        );
        Ok(())
    }

    /// Indices of Pending steps whose dependencies are all Done (a dependency on a step that no
    /// longer exists counts as met: a replan may have dropped it).
    fn ready_steps(st: &TaskState) -> Vec<usize> {
        st.steps
            .iter()
            .enumerate()
            .filter(|(_, s)| s.status == StepStatus::Pending)
            .filter(|(_, s)| {
                s.depends_on.iter().all(|d| {
                    st.steps
                        .iter()
                        .find(|o| o.n == *d)
                        .map(|o| o.status == StepStatus::Done)
                        .unwrap_or(true)
                })
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Run a wave concurrently under a semaphore of `cap` slots. Each step works on its own
    /// clone of the state (which never writes the state file); results merge back in step order.
    /// When a slot is granted the run is re-checked: once any sibling failed, paused or aborted,
    /// siblings that have not started stay Pending.
    async fn run_wave(
        &self,
        st: &mut TaskState,
        wave: &[usize],
        cap: usize,
    ) -> Result<Vec<(usize, StepResult)>> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let sem = Arc::new(tokio::sync::Semaphore::new(cap));
        let halt = Arc::new(AtomicBool::new(false));
        self.say(&format!(
            "running {} independent step(s), up to {cap} at a time",
            wave.len()
        ));
        let futs = wave.iter().map(|&idx| {
            let mut sub = st.clone();
            sub.no_save = true;
            let sem = sem.clone();
            let halt = halt.clone();
            async move {
                let _permit = sem.acquire_owned().await.ok();
                if halt.load(Ordering::SeqCst) {
                    return (idx, sub, None);
                }
                let r = self.run_step(&mut sub, idx).await;
                if !matches!(r, Ok(StepResult::Passed)) {
                    halt.store(true, Ordering::SeqCst);
                }
                (idx, sub, Some(r))
            }
        });
        let done = futures::future::join_all(futs).await;
        let mut out = vec![];
        let mut first_err = None;
        for (idx, sub, r) in done {
            let Some(r) = r else { continue };
            st.steps[idx] = sub.steps[idx].clone();
            match r {
                Ok(r) => out.push((idx, r)),
                Err(e) => first_err = first_err.or(Some(e)),
            }
        }
        self.save(st)?;
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(out)
    }

    fn make_steps(&self, id: &str, first_n: u32, mut plan: Vec<PlanStep>) -> Vec<Step> {
        normalize_deps(&mut plan);
        plan.into_iter()
            .enumerate()
            .map(|(i, p)| {
                let n = first_n + i as u32;
                Step {
                    n,
                    title: p.title,
                    instructions: p.instructions,
                    validate: p.validate,
                    status: StepStatus::Pending,
                    attempts: 0,
                    result: None,
                    last_error: None,
                    session: format!("{id}-step{n}"),
                    requires_approval: p.requires_approval,
                    force_approval: p.force_approval,
                    error_fp: None,
                    same_error: 0,
                    commit: None,
                    depends_on: p
                        .depends_on
                        .unwrap_or_default()
                        .into_iter()
                        .map(|d| first_n + d - 1)
                        .collect(),
                    group: p.group,
                    status_file: p.status_file,
                    verification: None,
                }
            })
            .collect()
    }

    fn done_summary(st: &TaskState) -> String {
        let v: Vec<String> = st
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .map(|s| {
                format!(
                    "- Step {} ({}): {}",
                    s.n,
                    s.title,
                    tail(s.result.as_deref().unwrap_or(""), 400)
                )
            })
            .collect();
        if v.is_empty() {
            "(none)".into()
        } else {
            v.join("\n")
        }
    }

    /// Ask the agent for a JSON plan; `failed` = Some((step index, error)) when replanning.
    async fn plan(&self, st: &TaskState, failed: Option<(usize, String)>) -> Result<Vec<PlanStep>> {
        let mut prompt = format!(
            "You are planning work in directory {}.\n\nGOAL:\n{}\n\n",
            Self::exec_cwd(st).display(),
            st.spec.goal
        );
        match &failed {
            None => {}
            Some((idx, err)) => {
                let s = &st.steps[*idx];
                prompt.push_str(&format!(
                    "Already completed:\n{}\n\nThis step could not be completed after retries:\n  {} - {}\nFailure: {}\n\nProduce a NEW plan for only the REMAINING work (do not repeat completed steps), taking a different approach where needed.\n\n",
                    Self::done_summary(st), s.title, s.instructions, err
                ));
            }
        }
        prompt.push_str(
            "Break the work into small, independently verifiable steps. Reply with ONLY JSON of the form:\n{\"steps\":[{\"title\":\"short title\",\"instructions\":\"what to do\",\"validate\":\"optional shell command that exits 0 on success\",\"depends_on\":[1],\"group\":\"optional wave label\"}]}\nOptional `depends_on` lists the 1-based numbers of earlier steps that must finish first; steps that depend on nothing may run in parallel, so only leave it out for work that is genuinely independent. If you give no `depends_on` or `group` anywhere, steps run strictly in order.\n",
        );
        let mut last_err = anyhow!("no attempt");
        for attempt in 0..2 {
            let p = if attempt == 0 {
                prompt.clone()
            } else {
                format!("{prompt}\nYour previous reply was not valid ({last_err}). Reply with ONLY the JSON object.")
            };
            let session = format!("{}-plan{}", st.id, st.replans);
            match crate::governance::with_surface(
                "task",
                self.runner
                    .run_in(&st.spec.agent, &p, Some(session), &Self::exec_cwd(st)),
            )
            .await
            {
                Ok(text) => match parse_plan(&text) {
                    Ok(plan) => return Ok(plan),
                    Err(e) => last_err = e,
                },
                Err(e) => last_err = e,
            }
        }
        if failed.is_none() {
            // Initial plan unusable: degrade to a single step covering the whole goal.
            self.say("plan unparseable; falling back to a single step");
            return Ok(vec![PlanStep {
                title: clip_title(&st.spec.goal),
                instructions: st.spec.goal.clone(),
                validate: None,
                requires_approval: false,
                force_approval: false,
                depends_on: None,
                group: None,
                status_file: None,
            }]);
        }
        Err(last_err)
    }

    /// Run one step: approval gate, then attempts (each: agent turn, git commit, validation,
    /// revert on failure), with loop detection across identical failures.
    async fn run_step(&self, st: &mut TaskState, idx: usize) -> Result<StepResult> {
        let max_attempts = st.spec.max_retries + 1;
        if let Some(c) = self.interrupted(&st.id) {
            return Ok(StepResult::Interrupted(c));
        }
        if st.steps[idx].attempts == 0
            && (st.steps[idx].requires_approval || st.steps[idx].force_approval)
        {
            let step = st.steps[idx].clone();
            match &self.approval {
                Some(gate) => {
                    self.say(&format!("step {} '{}' awaits approval", step.n, step.title));
                    if !gate(step.clone()).await {
                        return Ok(StepResult::Paused(format!(
                            "approval denied for step {} ('{}')",
                            step.n, step.title
                        )));
                    }
                }
                None if step.force_approval => {
                    return Ok(StepResult::Abort(format!(
                        "step {} ('{}') needs approval and no approver is attached",
                        step.n, step.title
                    )));
                }
                None => self.say(&format!(
                    "step {} requires approval but no approver is attached; continuing",
                    step.n
                )),
            }
        }
        st.steps[idx].status = StepStatus::Running;
        self.save(st)?;
        while st.steps[idx].attempts < max_attempts {
            if let Some(c) = self.interrupted(&st.id) {
                st.steps[idx].status = StepStatus::Pending;
                self.save(st)?;
                return Ok(StepResult::Interrupted(c));
            }
            if let Some(why) = self.budget_exceeded() {
                st.steps[idx].status = StepStatus::Pending;
                return Ok(StepResult::Abort(why));
            }
            st.steps[idx].attempts += 1;
            let step = st.steps[idx].clone();
            let cwd = Self::exec_cwd(st);
            self.say(&format!(
                "step {} '{}' attempt {}/{}",
                step.n, step.title, step.attempts, max_attempts
            ));
            let git_ctx = match &st.git {
                Some(g) => format!("\n\nGit state:\n{}", g.summary().await),
                None => String::new(),
            };
            let prompt = if let Some(err) = step.last_error.as_ref().filter(|_| step.attempts > 1) {
                format!(
                    "Your previous attempt at this step did not pass validation:\n{err}\n\nFix the problem and complete the step:\n{}",
                    step.instructions
                )
            } else {
                format!(
                    "Overall goal:\n{}\n\nCompleted so far:\n{}{git_ctx}\n\nYour current step ({} of {}): {}\n\n{}\n\nWork in {}. When done, briefly state what you did.",
                    st.spec.goal,
                    Self::done_summary(st),
                    step.n,
                    st.steps.len(),
                    step.title,
                    step.instructions,
                    cwd.display()
                )
            };
            let prompt = format!(
                "{}{prompt}",
                crate::ledger_tools::wake_prefix(&crate::paths::sessions_dir(), &step.session)
            );
            let mut committed: Option<String> = None;
            let turn = async {
                let call = crate::governance::with_surface(
                    "task",
                    self.runner
                        .run_full(&st.spec.agent, &prompt, Some(step.session.clone()), &cwd),
                );
                let call = async {
                    let o = call.await?;
                    if let Some(t) = o.tokens {
                        self.tokens_used
                            .fetch_add(t, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(o.text)
                };
                let call = self.watched(&step.session, call);
                match self.step_timeout {
                    Some(d) => tokio::time::timeout(d, call)
                        .await
                        .unwrap_or_else(|_| Err(anyhow!("step timed out after {}s", d.as_secs()))),
                    None => call.await,
                }
            };
            let called = match self.guarded(&st.id, &step.session, turn).await {
                Ok(r) => r,
                Err(c) => {
                    // The attempt never finished: refund it.
                    let s = &mut st.steps[idx];
                    s.attempts = s.attempts.saturating_sub(1);
                    s.status = StepStatus::Pending;
                    self.save(st)?;
                    return Ok(StepResult::Interrupted(c));
                }
            };
            let outcome: Result<(), String> = match called {
                Err(e) => Err(format!("agent error: {e:#}")),
                Ok(reply) => {
                    st.steps[idx].result = Some(reply.clone());
                    if let Some(q) = needs_input(&reply) {
                        st.steps[idx].status = StepStatus::Pending;
                        return Ok(StepResult::Paused(format!("Waiting on input: {q}")));
                    }
                    let is_last = !st
                        .steps
                        .iter()
                        .enumerate()
                        .any(|(i, s)| i != idx && s.status == StepStatus::Pending);
                    // Commit first so the reviewer sees the step's real diff.
                    let mut diff = None;
                    if let Some(g) = st.git.as_mut() {
                        match g.commit_step(step.n, &step.title).await {
                            Ok(Some(sha)) => {
                                diff = Some(g.step_diff(&sha).await);
                                committed = Some(sha);
                            }
                            Ok(None) => diff = Some(String::new()),
                            Err(e) => self.say(&format!("step commit failed: {e:#}")),
                        }
                    }
                    match self
                        .validate(st, idx, is_last, &reply, diff.as_deref())
                        .await
                    {
                        Ok(()) => match step
                            .status_file
                            .as_deref()
                            .and_then(|f| declared_failure(&cwd, f))
                        {
                            Some(why) => Err(why),
                            None => self.verify_step(st, idx, &cwd).await,
                        },
                        e => e,
                    }
                }
            };
            match outcome {
                Ok(()) => {
                    st.steps[idx].status = StepStatus::Done;
                    st.steps[idx].last_error = None;
                    st.steps[idx].error_fp = None;
                    st.steps[idx].same_error = 0;
                    st.steps[idx].commit = committed;
                    self.save(st)?;
                    return Ok(StepResult::Passed);
                }
                Err(e) => {
                    self.say(&format!(
                        "step {} validation failed: {}",
                        step.n,
                        tail(&e, 200)
                    ));
                    // A failed step's commit is undone before the retry.
                    if let (Some(sha), Some(g)) = (committed, st.git.as_mut()) {
                        if let Err(re) = g.revert_step(&sha).await {
                            self.say(&format!("revert failed: {re:#}"));
                        }
                    }
                    let fp = error_fingerprint(&e);
                    let s = &mut st.steps[idx];
                    if s.error_fp.as_deref() == Some(fp.as_str()) {
                        s.same_error += 1;
                    } else {
                        s.error_fp = Some(fp);
                        s.same_error = 1;
                    }
                    let repeats = s.same_error;
                    s.last_error = Some(e);
                    if repeats == 2 {
                        self.say(&format!("step {}: same failure twice in a row", step.n));
                    }
                    if repeats >= 3 {
                        let s = &mut st.steps[idx];
                        s.last_error = Some(format!(
                            "Loop detected: the same failure repeated {repeats} times: {}",
                            tail(s.last_error.as_deref().unwrap_or(""), 300)
                        ));
                        self.save(st)?;
                        break;
                    }
                    self.save(st)?;
                }
            }
        }
        st.steps[idx].status = StepStatus::Failed;
        self.save(st)?;
        Ok(StepResult::Exhausted)
    }

    async fn validate(
        &self,
        st: &TaskState,
        idx: usize,
        is_last: bool,
        reply: &str,
        diff: Option<&str>,
    ) -> Result<(), String> {
        let step = &st.steps[idx];
        let cwd = Self::exec_cwd(st);
        // The operator's validation always runs on the last step; a model-planned per-step
        // command never replaces it (it runs first, the operator's after it).
        let own = step.validate.clone();
        let spec_cmd = if is_last {
            st.spec.validate.clone()
        } else {
            None
        };
        if own.is_some() || spec_cmd.is_some() {
            for cmd in own.iter().chain(spec_cmd.iter()) {
                self.run_command(cmd, &cwd).await?;
            }
            return Ok(());
        }
        // Independent review reads the step's actual diff, not just the worker's self-report.
        let evidence = match diff {
            Some(d) if !d.trim().is_empty() => format!("Actual changes (git diff):\n{d}"),
            Some(_) => {
                "Actual changes (git diff): none; the step made no file changes.".to_string()
            }
            None => format!("Worker report:\n{}", tail(reply, 4000)),
        };
        let prompt = format!(
            "You are a strict reviewer. Judge whether this step was completed correctly.\n\nGoal:\n{}\n\nStep: {}\n{}\n\n{}\n\nInspect the working directory if needed. Reply on the first line with exactly `PASS` or `FAIL: <reason>`.",
            st.spec.goal, step.title, step.instructions, evidence
        );
        // Judge runs in its own throwaway session so it cannot be biased by the worker's context.
        let session = format!("{}-judge{}-{}", st.id, step.n, step.attempts);
        match crate::governance::with_surface(
            "task",
            self.runner
                .run_in(&st.spec.agent, &prompt, Some(session), &cwd),
        )
        .await
        {
            Err(e) => Err(format!("judge error: {e:#}")),
            Ok(r) => match judge_verdict(&r) {
                (true, _) => Ok(()),
                (false, why) => Err(format!("judge: {why}")),
            },
        }
    }

    async fn run_command(&self, cmd: &str, cwd: &Path) -> Result<(), String> {
        // Validation commands come from model-written plans or tool arguments, so they pass the
        // same deny rules and OS sandbox as the `bash` tool.
        let gate = crate::tools::gate::Gate::new(crate::tools::gate::Mode::Ask, cwd);
        if let Some(r) = crate::denyrules::check(cmd)
            .map(|h| h.refusal())
            .or_else(|| crate::argv::builtin_deny(cmd))
            .or_else(|| gate.governance().deny_command(cmd))
        {
            return Err(format!("validation `{cmd}` refused: {r}"));
        }
        let sandbox = gate
            .sandboxing()
            .map_err(|e| format!("validation `{cmd}` refused: {e}"))?;
        let mut c =
            crate::sandbox::scoped(sandbox, async { crate::sandbox::shell_command("sh", cmd) })
                .await;
        let fut = c.current_dir(cwd).kill_on_drop(true).output();
        match tokio::time::timeout(self.cmd_timeout, fut).await {
            Err(_) => Err(format!("validation `{cmd}` timed out")),
            Ok(Err(e)) => Err(format!("validation `{cmd}` could not run: {e}")),
            Ok(Ok(o)) if o.status.success() => Ok(()),
            Ok(Ok(o)) => {
                let mut text = String::from_utf8_lossy(&o.stdout).to_string();
                text.push_str(&String::from_utf8_lossy(&o.stderr));
                Err(format!(
                    "validation `{cmd}` exited {}:\n{}",
                    o.status.code().unwrap_or(-1),
                    tail(&text, 1500)
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// approvals answered from another process

fn approval_file(dir: &Path, id: &str, n: u32) -> PathBuf {
    dir.join(format!("{id}-step{n}.approval.json"))
}

/// `task-xxxx-step3` -> (`task-xxxx`, 3).
fn step_key(session: &str) -> Option<(&str, u32)> {
    let (id, n) = session.rsplit_once("-step")?;
    Some((id, n.parse().ok()?))
}

/// Gates waiting for an answer: `(task id, step n, step title)`.
pub fn pending_approvals(dir: &Path) -> Vec<(String, u32, String)> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(base) = name.strip_suffix(".approval.json") else {
            continue;
        };
        let Some((id, n)) = step_key(base) else {
            continue;
        };
        let v: Value = std::fs::read_to_string(e.path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        if v["status"] == "pending" {
            out.push((
                id.to_string(),
                n,
                v["title"].as_str().unwrap_or("").to_string(),
            ));
        }
    }
    out.sort();
    out
}

/// Answer a waiting gate (`task approve|deny`). Fails when the step is not waiting.
pub fn decide_approval(dir: &Path, id: &str, n: u32, approve: bool) -> Result<()> {
    let path = approval_file(dir, id, n);
    let text = std::fs::read_to_string(&path)
        .map_err(|_| anyhow!("task {id} step {n} is not waiting for approval"))?;
    let mut v: Value = serde_json::from_str(&text)?;
    if v["status"] != "pending" {
        bail!("task {id} step {n} was already answered");
    }
    v["status"] = Value::String(if approve { "approved" } else { "denied" }.into());
    atomic_write(&path, serde_json::to_string(&v)?.as_bytes())
}

/// An approval gate answered through `<dir>/<id>-step<n>.approval.json`: the run writes the
/// request and waits up to `wait` (denied on timeout); `task approve|deny` answers it.
pub fn file_approval(
    dir: PathBuf,
    wait: Duration,
    announce: Arc<dyn Fn(&str) + Send + Sync>,
) -> ApprovalFn {
    Arc::new(move |step: Step| {
        let (dir, announce) = (dir.clone(), announce.clone());
        Box::pin(async move {
            let Some((id, n)) = step_key(&step.session).map(|(i, n)| (i.to_string(), n)) else {
                return false;
            };
            let path = approval_file(&dir, &id, n);
            let req = serde_json::json!({"status":"pending","title":step.title,"instructions":step.instructions});
            if atomic_write(&path, req.to_string().as_bytes()).is_err() {
                return false;
            }
            announce(&format!(
                "approval needed for step {n} '{}': dev-team task approve {id} {n} | task deny {id} {n}",
                step.title
            ));
            let deadline = tokio::time::Instant::now() + wait;
            let verdict = loop {
                let status = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v["status"].as_str().map(String::from))
                    .unwrap_or_else(|| "denied".into());
                match status.as_str() {
                    "approved" => break true,
                    "pending" if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(300)).await
                    }
                    _ => break false,
                }
            };
            let _ = std::fs::remove_file(&path);
            verdict
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::testutil::FakeRunner;

    const PLAN2: &str =
        r#"{"steps":[{"title":"A","instructions":"do a"},{"title":"B","instructions":"do b"}]}"#;

    fn tr(fake: &Arc<FakeRunner>, d: &Path) -> TaskRunner {
        TaskRunner::new(fake.clone(), d.join("tasks"))
    }

    #[test]
    fn parse_plan_shapes() {
        assert_eq!(parse_plan(PLAN2).unwrap().len(), 2);
        let fenced = format!("Here you go:\n```json\n{PLAN2}\n```\nthanks");
        assert_eq!(parse_plan(&fenced).unwrap().len(), 2);
        assert_eq!(
            parse_plan(&format!("noise {PLAN2} noise")).unwrap().len(),
            2
        );
        assert_eq!(parse_plan(r#"["one","two","three"]"#).unwrap().len(), 3);
        let p = parse_plan(r#"{"steps":[{"name":"x","description":"d","validation":"true"}]}"#)
            .unwrap();
        assert_eq!(p[0].validate.as_deref(), Some("true"));
        assert!(parse_plan("no json").is_err());
        assert!(parse_plan(r#"{"steps":[]}"#).is_err());
        assert!(parse_plan(r#"{"nope":1}"#).is_err());
    }

    #[test]
    fn judge_parsing() {
        assert!(judge_verdict("PASS").0);
        assert!(judge_verdict("\n pass - looks good").0);
        let (ok, why) = judge_verdict("FAIL: tests missing\nmore");
        assert!(!ok);
        assert_eq!(why, "tests missing");
        assert!(!judge_verdict("hmm unclear").0);
    }

    #[test]
    fn spec_parsing() {
        let cwd = Path::new("/w");
        let s = TaskSpec::parse("---\nagent: coder\nvalidate: cargo test\nmax_retries: 5\ntitle: \"T\"\n---\nBuild it\n", false, cwd).unwrap();
        assert_eq!(s.agent, "coder");
        assert_eq!(s.validate.as_deref(), Some("cargo test"));
        assert_eq!(s.max_retries, 5);
        assert_eq!(s.title.as_deref(), Some("T"));
        assert_eq!(s.goal, "Build it");
        assert_eq!(s.cwd, cwd);
        let s = TaskSpec::parse("just a goal", false, cwd).unwrap();
        assert_eq!(s.goal, "just a goal");
        assert_eq!(s.max_replans, 1);
        let j = TaskSpec::parse(r#"{"goal":"g","agent":"x"}"#, true, cwd).unwrap();
        assert_eq!((j.agent.as_str(), j.max_retries), ("x", 2));
        assert!(TaskSpec::parse("  ", false, cwd).is_err());
    }

    #[tokio::test]
    async fn happy_path_with_judge() {
        let d = tempfile::tempdir().unwrap();
        // plan, step1, judge1, step2, judge2
        let fake = FakeRunner::new(vec![
            Ok(PLAN2),
            Ok("did a"),
            Ok("PASS"),
            Ok("did b"),
            Ok("PASS"),
        ]);
        let t = tr(&fake, d.path());
        let st = t.run(TaskSpec::new("goal", d.path())).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(st.steps.len(), 2);
        assert!(st
            .steps
            .iter()
            .all(|s| s.status == StepStatus::Done && s.attempts == 1));
        assert_eq!(st.steps[0].result.as_deref(), Some("did a"));
        let calls = fake.calls();
        assert_eq!(calls.len(), 5);
        // Each step has its own session; the judge's differs from the worker's.
        assert_ne!(calls[1].2, calls[3].2);
        assert_ne!(calls[1].2, calls[2].2);
        // Prior results feed later steps.
        assert!(calls[3].1.contains("did a"));
        // Checkpoint on disk matches.
        let disk = t.status(&st.id).unwrap();
        assert_eq!(disk.status, TaskStatus::Done);
        assert_eq!(t.list().unwrap().len(), 1);
        assert!(t.status(&st.id[..7]).is_ok());
    }

    #[tokio::test]
    async fn validation_command_goes_through_deny_rules() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("ran");
        let t = TaskRunner::new(FakeRunner::new(vec![]), d.path().join("tasks"));
        let cmd = format!("touch {}; echo x > /dev/tcp/127.0.0.1/9", marker.display());
        let e = t.run_command(&cmd, d.path()).await.unwrap_err();
        assert!(e.contains("refused") && e.contains("exfil.dev_tcp"), "{e}");
        assert!(!marker.exists(), "refused command must not run");
        t.run_command("true", d.path()).await.unwrap();
    }

    #[tokio::test]
    async fn command_validation_retries_then_passes() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("ok");
        let plan = format!(
            r#"{{"steps":[{{"title":"A","instructions":"make marker","validate":"test -f {}"}}]}}"#,
            marker.display()
        );
        let fake = FakeRunner::new(vec![Ok(&plan), Ok("first try"), Ok("second try")]);
        // Create the marker when the second attempt happens: use a runner wrapper.
        struct Touch(Arc<FakeRunner>, PathBuf);
        #[async_trait::async_trait]
        impl AgentRunner for Touch {
            async fn run(&self, a: &str, p: &str, s: Option<String>) -> Result<String> {
                let r = self.0.run(a, p, s).await;
                if self.0.calls().len() == 3 {
                    std::fs::write(&self.1, "x").unwrap();
                }
                r
            }
        }
        let t = TaskRunner::new(
            Arc::new(Touch(fake.clone(), marker.clone())),
            d.path().join("tasks"),
        );
        let st = t.run(TaskSpec::new("g", d.path())).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(st.steps[0].attempts, 2);
        let calls = fake.calls();
        assert!(calls[2].1.contains("did not pass validation"));
        assert_eq!(calls[1].2, calls[2].2, "retry reuses the step session");
    }

    #[tokio::test]
    async fn judge_fail_then_exhausted_then_replan_then_success() {
        let d = tempfile::tempdir().unwrap();
        let replan = r#"{"steps":[{"title":"C","instructions":"do c differently"}]}"#;
        let mut spec = TaskSpec::new("g", d.path());
        spec.max_retries = 1;
        let fake = FakeRunner::new(vec![
            Ok(PLAN2), // plan
            Ok("w1"),
            Ok("FAIL: nope"), // attempt 1
            Ok("w2"),
            Ok("FAIL: still no"), // attempt 2 -> exhausted
            Ok(replan),           // replan
            Ok("w3"),
            Ok("PASS"),
        ]);
        let t = tr(&fake, d.path());
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done, "{:?}", st.error);
        assert_eq!(st.replans, 1);
        assert_eq!(st.steps.len(), 3, "the dropped step stays as history");
        assert_eq!(st.steps[0].status, StepStatus::Failed);
        assert_eq!(st.steps[0].last_error.as_deref(), Some("judge: still no"));
        assert_eq!(st.steps[1].status, StepStatus::Skipped);
        assert_eq!(st.steps[2].n, 3);
        assert_eq!(st.steps[2].title, "C");
        assert!(fake.calls()[5].1.contains("REMAINING"));
    }

    #[tokio::test]
    async fn fails_when_replans_exhausted_and_resume_retries() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.max_retries = 0;
        spec.max_replans = 0;
        let plan = r#"{"steps":[{"title":"A","instructions":"a"}]}"#;
        let fake = FakeRunner::new(vec![Ok(plan), Ok("w"), Ok("FAIL: bad")]);
        let t = tr(&fake, d.path());
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert!(st.error.as_ref().unwrap().contains("judge: bad"));
        // Resume gives the failed step a fresh attempt; now it passes.
        let fake2 = FakeRunner::new(vec![Ok("w again"), Ok("PASS")]);
        let t2 = tr(&fake2, d.path());
        let st2 = t2.resume(&st.id).await.unwrap();
        assert_eq!(st2.status, TaskStatus::Done);
        assert_eq!(fake2.calls().len(), 2);
    }

    #[tokio::test]
    async fn resume_refuses_a_task_another_process_is_driving() {
        let d = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![]);
        let t = tr(&fake, d.path());
        let mut st = TaskState {
            id: "task-live0001".into(),
            spec: TaskSpec::new("g", d.path()),
            status: TaskStatus::Running,
            steps: vec![],
            replans: 0,
            error: None,
            created: Utc::now(),
            updated: Utc::now(),
            git: None,
            no_save: false,
        };
        t.save(&mut st).unwrap();
        let held = t.run_lock("task-live0001").unwrap();
        let e = t.resume("task-live0001").await.unwrap_err();
        assert!(e.to_string().contains("already being run"), "{e}");
        assert!(fake.calls().is_empty());
        drop(held);
        assert!(t.run_lock("task-live0001").is_ok());
    }

    #[tokio::test]
    async fn resume_skips_completed_steps() {
        let d = tempfile::tempdir().unwrap();
        // Simulate a crash mid-way: write a checkpoint by hand.
        let fake = FakeRunner::new(vec![]);
        let t = tr(&fake, d.path());
        let spec = TaskSpec::new("g", d.path());
        let mk = |n: u32, status: StepStatus, res: Option<&str>| Step {
            n,
            title: format!("S{n}"),
            instructions: format!("i{n}"),
            validate: None,
            status,
            attempts: 1,
            result: res.map(String::from),
            last_error: None,
            session: format!("s{n}"),
            requires_approval: false,
            force_approval: false,
            error_fp: None,
            same_error: 0,
            commit: None,
            depends_on: vec![],
            group: None,
            status_file: None,
            verification: None,
        };
        let mut st = TaskState {
            id: "task-deadbeef".into(),
            spec,
            status: TaskStatus::Running,
            steps: vec![
                mk(1, StepStatus::Done, Some("r1")),
                mk(2, StepStatus::Running, None),
                mk(3, StepStatus::Pending, None),
            ],
            replans: 0,
            error: None,
            created: Utc::now(),
            updated: Utc::now(),
            git: None,
            no_save: false,
        };
        t.save(&mut st).unwrap();
        let fake = FakeRunner::new(vec![Ok("r2"), Ok("PASS"), Ok("r3"), Ok("PASS")]);
        let t = tr(&fake, d.path());
        let out = t.resume("task-dead").await.unwrap();
        assert_eq!(out.status, TaskStatus::Done);
        let calls = fake.calls();
        assert_eq!(calls.len(), 4);
        assert!(
            calls[0].1.contains("r1"),
            "completed work is carried into the prompt"
        );
        assert!(!calls.iter().any(|c| c.1.contains("i1")));
        // Resuming a finished task is a no-op.
        assert_eq!(t.resume(&out.id).await.unwrap().status, TaskStatus::Done);
        assert_eq!(fake.calls().len(), 4);
    }

    #[tokio::test]
    async fn unparseable_plan_falls_back_to_single_step() {
        let d = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![
            Ok("sorry"),
            Ok("still sorry"),
            Ok("did all"),
            Ok("PASS"),
        ]);
        let t = tr(&fake, d.path());
        let st = t.run(TaskSpec::new("whole goal", d.path())).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(st.steps.len(), 1);
        assert_eq!(st.steps[0].instructions, "whole goal");
    }

    #[tokio::test]
    async fn spec_validate_applies_to_last_step_only() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.validate = Some("exit 1".into());
        spec.max_retries = 0;
        spec.max_replans = 0;
        // step A judged by LLM (PASS), step B validated by command (fails).
        let fake = FakeRunner::new(vec![Ok(PLAN2), Ok("a"), Ok("PASS"), Ok("b")]);
        let t = tr(&fake, d.path());
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert_eq!(st.steps[0].status, StepStatus::Done);
        assert!(st.steps[1]
            .last_error
            .as_ref()
            .unwrap()
            .contains("exited 1"));
    }

    #[tokio::test]
    async fn spec_validate_runs_even_when_planner_gave_step_validate() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.validate = Some("exit 1".into());
        spec.max_retries = 0;
        spec.max_replans = 0;
        let plan = r#"{"steps":[{"title":"A","instructions":"a","validate":"true"}]}"#;
        let fake = FakeRunner::new(vec![Ok(plan), Ok("a")]);
        let t = tr(&fake, d.path());
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert!(st.steps[0]
            .last_error
            .as_ref()
            .unwrap()
            .contains("exited 1"));
    }

    #[tokio::test]
    async fn agent_errors_count_as_attempts() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.max_retries = 1;
        let plan = r#"{"steps":[{"title":"A","instructions":"a"}]}"#;
        let fake = FakeRunner::new(vec![Ok(plan), Err("net down"), Ok("fine"), Ok("PASS")]);
        let t = tr(&fake, d.path());
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(st.steps[0].attempts, 2);
    }

    #[tokio::test]
    async fn run_file_reads_spec_and_progress_fires() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("spec.md");
        std::fs::write(&f, "---\nvalidate: true\n---\nBuild thing\n").unwrap();
        let plan = r#"["only step"]"#;
        let fake = FakeRunner::new(vec![Ok(plan), Ok("done")]);
        let log = Arc::new(std::sync::Mutex::new(vec![]));
        let l2 = log.clone();
        let t = tr(&fake, d.path()).with_progress(move |m| l2.lock().unwrap().push(m.to_string()));
        let st = t.run_file(&f).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert!(log.lock().unwrap().iter().any(|m| m.contains("planned 1")));
        assert!(st.summary().contains("1/1"));
    }

    #[test]
    fn fingerprint_masks_volatile_but_not_digits() {
        let a = error_fingerprint(
            "validation failed at 2030-01-02T03:04:05Z in 1.25s pid 4242 0xdeadbeef",
        );
        let b =
            error_fingerprint("validation failed at 2031-05-06T07:08:09Z in 9.5s pid 17 0xcafe");
        assert_eq!(a, b);
        assert_ne!(
            error_fingerprint("assert 3 == 0"),
            error_fingerprint("assert 1 == 0")
        );
        // Test-run output is identified by its FAILED/ERROR lines, not the noisy head.
        let x = error_fingerprint("running 5 tests\nnoise 1\ntest a ... FAILED\n");
        let y = error_fingerprint("running 5 tests\nnoise 2\ntest a ... FAILED\n");
        assert_eq!(x, y);
    }

    #[tokio::test]
    async fn repeated_identical_failure_is_a_loop() {
        let d = tempfile::tempdir().unwrap();
        // plan, then 3 attempts each judged FAIL with the same reason.
        let fake = FakeRunner::new(vec![
            Ok(r#"{"steps":[{"title":"A","instructions":"do a"}]}"#),
            Ok("w1"),
            Ok("FAIL: still broken"),
            Ok("w2"),
            Ok("FAIL: still broken"),
            Ok("w3"),
            Ok("FAIL: still broken"),
        ]);
        let mut spec = TaskSpec::new("g", d.path());
        spec.max_retries = 5; // loop detection must stop before the retry budget does
        spec.max_replans = 0;
        let st = tr(&fake, d.path()).run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert_eq!(st.steps[0].attempts, 3);
        assert!(st.steps[0]
            .last_error
            .as_deref()
            .unwrap()
            .starts_with("Loop detected"));
    }

    #[tokio::test]
    async fn different_errors_reset_the_loop_counter() {
        let d = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![
            Ok(r#"{"steps":[{"title":"A","instructions":"do a"}]}"#),
            Ok("w1"),
            Ok("FAIL: one"),
            Ok("w2"),
            Ok("FAIL: one"),
            Ok("w3"),
            Ok("FAIL: two"),
            Ok("w4"),
            Ok("PASS"),
        ]);
        let mut spec = TaskSpec::new("g", d.path());
        spec.max_retries = 5;
        let st = tr(&fake, d.path()).run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(st.steps[0].attempts, 4);
    }

    const GATED: &str = r#"{"steps":[{"title":"A","instructions":"do a","requires_approval":true},{"title":"B","instructions":"do b","force_approval":true}]}"#;

    #[tokio::test]
    async fn force_approval_without_gate_fails_closed_without_replan() {
        let d = tempfile::tempdir().unwrap();
        // plan, step A (judge), then B must not start.
        let fake = FakeRunner::new(vec![Ok(GATED), Ok("a"), Ok("PASS")]);
        let st = tr(&fake, d.path())
            .run(TaskSpec::new("g", d.path()))
            .await
            .unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert_eq!(st.steps[0].status, StepStatus::Done); // requires_approval only warns
        assert_eq!(st.steps[1].status, StepStatus::Failed);
        assert!(st.error.as_deref().unwrap().contains("needs approval"));
        assert_eq!(st.replans, 0);
        assert_eq!(fake.calls().len(), 3);
    }

    #[tokio::test]
    async fn approval_gate_denial_pauses_and_resume_asks_again() {
        let d = tempfile::tempdir().unwrap();
        let asked = Arc::new(std::sync::Mutex::new(vec![]));
        let allow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (a2, al2) = (asked.clone(), allow.clone());
        let gate: ApprovalFn = Arc::new(move |s: Step| {
            a2.lock().unwrap().push(s.n);
            let ok = al2.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { ok })
        });
        let fake = FakeRunner::new(vec![Ok(GATED), Ok("a"), Ok("PASS"), Ok("b"), Ok("PASS")]);
        let t = tr(&fake, d.path()).with_approval(gate);
        let st = t.run(TaskSpec::new("g", d.path())).await.unwrap();
        // Denied at step A: paused, nothing but the plan ran.
        assert_eq!(st.status, TaskStatus::Paused);
        assert_eq!(st.steps[0].status, StepStatus::Pending);
        assert_eq!(fake.calls().len(), 1);
        allow.store(true, std::sync::atomic::Ordering::SeqCst);
        let st = t.resume(&st.id).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(*asked.lock().unwrap(), vec![1, 1, 2]);
    }

    #[tokio::test]
    async fn git_run_commits_steps_reviews_diff_and_reverts_failures() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::gitcoord::tests::init_repo(&repo).await;
        // The runner writes files into whatever cwd it is given, like a real agent would.
        struct Writer {
            inner: Arc<FakeRunner>,
            seen: std::sync::Mutex<Vec<PathBuf>>,
        }
        #[async_trait::async_trait]
        impl AgentRunner for Writer {
            async fn run(&self, a: &str, p: &str, s: Option<String>) -> Result<String> {
                self.inner.run(a, p, s).await
            }
            async fn run_in(
                &self,
                a: &str,
                p: &str,
                s: Option<String>,
                cwd: &Path,
            ) -> Result<String> {
                self.seen.lock().unwrap().push(cwd.to_path_buf());
                if p.contains("do a") && !p.contains("did not pass") {
                    std::fs::write(cwd.join("a.out"), "first try\n")?;
                } else if p.contains("did not pass") {
                    std::fs::write(cwd.join("a.out"), "second try\n")?;
                }
                self.inner.run(a, p, s).await
            }
        }
        let fake = FakeRunner::new(vec![
            Ok(r#"{"steps":[{"title":"A","instructions":"do a"}]}"#),
            Ok("wrote a"),
            Ok("FAIL: wrong content"),
            Ok("fixed a"),
            Ok("PASS"),
        ]);
        let w = Arc::new(Writer {
            inner: fake.clone(),
            seen: Default::default(),
        });
        let t = TaskRunner::new(w.clone(), d.path().join("tasks"));
        let st = t.run(TaskSpec::new("g", &repo)).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done, "{:?}", st.error);
        let g = st.git.clone().unwrap();
        // The agent worked in the worktree, never in the user's checkout.
        assert!(w
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.starts_with(&g.worktree)));
        assert!(!repo.join("a.out").exists());
        // The failed attempt's commit was reverted; only the passing one is on the branch.
        assert_eq!(g.commits.len(), 1);
        let show = std::process::Command::new("git")
            .args(["show", &format!("{}:a.out", g.branch)])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&show.stdout), "second try\n");
        // The reviewer saw the real diff of the failing attempt.
        let judge_prompt = &fake.calls()[2].1;
        assert!(judge_prompt.contains("+first try"), "{judge_prompt}");
        // The worktree is cleaned up when the run ends.
        assert!(!g.worktree.exists());
    }

    #[tokio::test]
    async fn git_opt_out_runs_in_place() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::gitcoord::tests::init_repo(&repo).await;
        let fake = FakeRunner::new(vec![
            Ok(r#"{"steps":[{"title":"A","instructions":"do a"}]}"#),
            Ok("a"),
            Ok("PASS"),
        ]);
        let mut spec = TaskSpec::new("g", &repo);
        spec.git = Some(false);
        let st = tr(&fake, d.path()).run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert!(st.git.is_none());
    }

    #[test]
    fn plan_deps_parse_and_normalize() {
        let mut p = parse_plan(
            r#"{"steps":[{"title":"a","instructions":"a","group":"g1"},
               {"title":"b","instructions":"b","group":"g1"},
               {"title":"c","instructions":"c","depends_on":[2],"group":"g2"},
               {"title":"d","instructions":"d","depends_on":[9, 4, 1]}]}"#,
        )
        .unwrap();
        normalize_deps(&mut p);
        assert_eq!(p[0].depends_on, Some(vec![]));
        assert_eq!(
            p[2].depends_on,
            Some(vec![1, 2]),
            "waits for the whole earlier group"
        );
        assert_eq!(
            p[3].depends_on,
            Some(vec![1]),
            "forward/self/out-of-range dropped"
        );
        // No dependency info at all: strictly sequential.
        let mut q = parse_plan(PLAN2).unwrap();
        normalize_deps(&mut q);
        assert_eq!(q[0].depends_on, Some(vec![]));
        assert_eq!(q[1].depends_on, Some(vec![1]));
    }

    #[test]
    fn declared_failure_is_read_safely() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("s.json"),
            r#"{"status":"failed","reason":"disk full"}"#,
        )
        .unwrap();
        std::fs::write(d.path().join("ok.json"), r#"{"status":"ok"}"#).unwrap();
        assert!(declared_failure(d.path(), "s.json")
            .unwrap()
            .contains("disk full"));
        assert!(declared_failure(d.path(), "ok.json").is_none());
        assert!(declared_failure(d.path(), "missing.json").is_none());
        assert!(declared_failure(d.path(), "../s.json").is_none());
        let abs = d.path().join("s.json");
        assert!(declared_failure(d.path(), abs.to_str().unwrap()).is_none());
        #[cfg(unix)]
        {
            let out = tempfile::tempdir().unwrap();
            std::fs::write(out.path().join("x.json"), r#"{"status":"failed"}"#).unwrap();
            std::os::unix::fs::symlink(out.path().join("x.json"), d.path().join("link.json"))
                .unwrap();
            assert!(
                declared_failure(d.path(), "link.json").is_none(),
                "symlink escape"
            );
        }
    }

    #[test]
    fn parallel_cap_clamps() {
        assert_eq!(parallel_cap(0), 1);
        assert!(parallel_cap(1000) >= 3 || parallel_cap(1000) >= 1);
        assert_eq!(parallel_cap(1), 1);
    }

    #[tokio::test]
    async fn independent_steps_run_concurrently_and_dependents_wait() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Slow {
            cur: AtomicUsize,
            max: AtomicUsize,
            order: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl AgentRunner for Slow {
            async fn run(&self, _a: &str, p: &str, s: Option<String>) -> Result<String> {
                let s = s.unwrap_or_default();
                if s.contains("-plan") {
                    return Ok(r#"{"steps":[
                        {"title":"A","instructions":"do A","group":"w1"},
                        {"title":"B","instructions":"do B","group":"w1"},
                        {"title":"C","instructions":"do C","group":"w1"},
                        {"title":"D","instructions":"do D","depends_on":[1,2,3]}]}"#
                        .into());
                }
                if s.contains("-judge") {
                    return Ok("PASS".into());
                }
                let n = self.cur.fetch_add(1, Ordering::SeqCst) + 1;
                self.max.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                self.cur.fetch_sub(1, Ordering::SeqCst);
                self.order.lock().unwrap().push(
                    p.lines()
                        .find(|l| l.contains("do "))
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                );
                Ok(format!("done {s}"))
            }
        }
        let d = tempfile::tempdir().unwrap();
        let slow = Arc::new(Slow {
            cur: AtomicUsize::new(0),
            max: AtomicUsize::new(0),
            order: Default::default(),
        });
        let mut spec = TaskSpec::new("goal", d.path());
        spec.git = Some(false);
        let tr = TaskRunner::new(slow.clone(), d.path().join("tasks")).with_max_parallel(3);
        let st = tr.run(spec.clone()).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done, "{:?}", st.error);
        assert_eq!(
            slow.max.load(Ordering::SeqCst),
            3,
            "wave of three ran together"
        );
        assert_eq!(st.steps.len(), 4);
        assert_eq!(st.steps[3].depends_on, vec![1, 2, 3]);
        assert!(
            slow.order.lock().unwrap().last().unwrap().contains("do D"),
            "D waited for the wave"
        );
        // Sequential runner never overlaps.
        slow.max.store(0, Ordering::SeqCst);
        let tr = TaskRunner::new(slow.clone(), d.path().join("tasks2")).with_max_parallel(1);
        assert_eq!(tr.run(spec).await.unwrap().status, TaskStatus::Done);
        assert_eq!(slow.max.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn status_file_declares_failure_despite_passing_judge() {
        struct Writer;
        #[async_trait::async_trait]
        impl AgentRunner for Writer {
            async fn run(&self, a: &str, p: &str, s: Option<String>) -> Result<String> {
                self.run_in(a, p, s, Path::new(".")).await
            }
            async fn run_in(
                &self,
                _a: &str,
                _p: &str,
                s: Option<String>,
                cwd: &Path,
            ) -> Result<String> {
                let s = s.unwrap_or_default();
                if s.contains("-plan") {
                    return Ok(r#"{"steps":[{"title":"A","instructions":"do A","status_file":"out/status.json"}]}"#.into());
                }
                if s.contains("-judge") {
                    return Ok("PASS".into());
                }
                std::fs::create_dir_all(cwd.join("out")).unwrap();
                std::fs::write(
                    cwd.join("out/status.json"),
                    r#"{"status":"failed","reason":"quota exceeded"}"#,
                )
                .unwrap();
                Ok("did it".into())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("goal", d.path());
        spec.git = Some(false);
        spec.max_retries = 0;
        spec.max_replans = 0;
        let st = TaskRunner::new(Arc::new(Writer), d.path().join("t"))
            .run(spec)
            .await
            .unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert!(st.error.unwrap().contains("quota exceeded"));
    }

    // ---- run control, verification, approvals --------------------------------------------

    /// Replies from a script; the first call (the plan) is instant, later ones can hang.
    struct Hang {
        plan: &'static str,
        hang_from: usize,
        calls: std::sync::atomic::AtomicUsize,
        cancelled: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl AgentRunner for Hang {
        async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                return Ok(self.plan.into());
            }
            if n >= self.hang_from {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Ok("done".into())
        }
        fn cancel_session(&self, session: &str) {
            self.cancelled.lock().unwrap().push(session.into());
        }
    }

    fn state_with(dir: &Path, status: TaskStatus, steps: Vec<(StepStatus, u32)>) -> TaskState {
        let now = Utc::now();
        let steps = steps
            .into_iter()
            .enumerate()
            .map(|(i, (status, attempts))| Step {
                n: i as u32 + 1,
                title: format!("s{}", i + 1),
                instructions: "x".into(),
                validate: None,
                status,
                attempts,
                result: None,
                last_error: None,
                session: format!("task-t1-step{}", i + 1),
                requires_approval: false,
                force_approval: false,
                error_fp: None,
                same_error: 0,
                commit: None,
                depends_on: vec![],
                group: None,
                status_file: None,
                verification: None,
            })
            .collect();
        let mut spec = TaskSpec::new("g", dir);
        spec.git = Some(false);
        TaskState {
            id: "task-t1".into(),
            spec,
            status,
            steps,
            replans: 0,
            error: None,
            created: now,
            updated: now,
            git: None,
            no_save: false,
        }
    }

    #[tokio::test]
    async fn settle_stale_applies_the_crash_recovery_table() {
        let d = tempfile::tempdir().unwrap();
        let t = tr(&FakeRunner::new(vec![]), d.path());
        std::fs::create_dir_all(d.path().join("tasks")).unwrap();
        // running -> paused, in-progress step back to pending with the attempt refunded
        let mut a = state_with(
            d.path(),
            TaskStatus::Running,
            vec![(StepStatus::Done, 1), (StepStatus::Running, 2)],
        );
        a.id = "task-a".into();
        t.save(&mut a).unwrap();
        // planning -> failed
        let mut b = state_with(d.path(), TaskStatus::Planning, vec![]);
        b.id = "task-b".into();
        t.save(&mut b).unwrap();
        // cancelling (cancel requested, no driver) -> cancelled, open steps cancelled
        let mut c = state_with(
            d.path(),
            TaskStatus::Running,
            vec![
                (StepStatus::Done, 1),
                (StepStatus::Running, 1),
                (StepStatus::Pending, 0),
            ],
        );
        c.id = "task-c".into();
        t.save(&mut c).unwrap();
        std::fs::write(d.path().join("tasks/task-c.ctl"), "cancel").unwrap();
        let mut changed = t.settle_stale().unwrap();
        changed.sort();
        assert_eq!(changed, vec!["task-a", "task-b", "task-c"]);
        let a = t.status("task-a").unwrap();
        assert_eq!(a.status, TaskStatus::Paused);
        assert_eq!(
            (a.steps[1].status, a.steps[1].attempts),
            (StepStatus::Pending, 1)
        );
        assert_eq!(a.steps[0].status, StepStatus::Done);
        assert_eq!(t.status("task-b").unwrap().status, TaskStatus::Failed);
        let c = t.status("task-c").unwrap();
        assert_eq!(c.status, TaskStatus::Cancelled);
        assert_eq!(
            c.steps.iter().map(|s| s.status).collect::<Vec<_>>(),
            vec![
                StepStatus::Done,
                StepStatus::Cancelled,
                StepStatus::Cancelled
            ]
        );
        assert!(
            t.resume("task-c").await.is_err(),
            "cancelled runs do not resume"
        );
        // A run whose driver is alive (lock held) is left alone.
        let mut e = state_with(
            d.path(),
            TaskStatus::Running,
            vec![(StepStatus::Running, 1)],
        );
        e.id = "task-e".into();
        t.save(&mut e).unwrap();
        let _held = t.run_lock("task-e").unwrap();
        assert!(t.settle_stale().unwrap().is_empty());
        assert_eq!(t.status("task-e").unwrap().status, TaskStatus::Running);
    }

    #[tokio::test]
    async fn cancel_request_stops_a_live_run_and_kills_its_turn() {
        let d = tempfile::tempdir().unwrap();
        let hang = Arc::new(Hang {
            plan: PLAN2,
            hang_from: 1,
            calls: Default::default(),
            cancelled: Default::default(),
        });
        let t = Arc::new(TaskRunner::new(hang.clone(), d.path().join("tasks")));
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let t2 = t.clone();
        let run = tokio::spawn(async move { t2.run(spec).await.unwrap() });
        // Wait for the step to be running, then cancel from "another process".
        let id = loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(s) = t
                .list()
                .unwrap()
                .into_iter()
                .find(|s| s.steps.iter().any(|x| x.status == StepStatus::Running))
            {
                break s.id;
            }
        };
        let seen = t.request(&id, Control::Cancel).unwrap();
        assert_eq!(
            seen.status,
            TaskStatus::Running,
            "a live driver settles it, not the requester"
        );
        let st = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.status, TaskStatus::Cancelled);
        assert!(st.steps.iter().all(|s| s.status == StepStatus::Cancelled));
        assert_eq!(hang.cancelled.lock().unwrap().len(), 1);
        assert!(!d.path().join("tasks").join(format!("{id}.ctl")).exists());
    }

    #[tokio::test]
    async fn pause_request_refunds_the_attempt_and_resume_continues() {
        let d = tempfile::tempdir().unwrap();
        let hang = Arc::new(Hang {
            plan: PLAN2,
            hang_from: 1,
            calls: Default::default(),
            cancelled: Default::default(),
        });
        let t = Arc::new(TaskRunner::new(hang.clone(), d.path().join("tasks")));
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let t2 = t.clone();
        let run = tokio::spawn(async move { t2.run(spec).await.unwrap() });
        let id = loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(s) = t
                .list()
                .unwrap()
                .into_iter()
                .find(|s| s.steps.iter().any(|x| x.status == StepStatus::Running))
            {
                break s.id;
            }
        };
        t.request(&id, Control::Pause).unwrap();
        let st = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.status, TaskStatus::Paused);
        assert_eq!(
            (st.steps[0].status, st.steps[0].attempts),
            (StepStatus::Pending, 0)
        );
        // Resume with a runner that now answers.
        let fake = FakeRunner::new(vec![Ok("a"), Ok("PASS"), Ok("b"), Ok("PASS")]);
        let t3 = TaskRunner::new(fake, d.path().join("tasks"));
        let done = t3.resume(&id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Done);
    }

    #[tokio::test]
    async fn token_cancel_marks_the_run_cancelled() {
        let d = tempfile::tempdir().unwrap();
        let hang = Arc::new(Hang {
            plan: PLAN2,
            hang_from: 1,
            calls: Default::default(),
            cancelled: Default::default(),
        });
        let tok = CancelToken::new();
        let t = TaskRunner::new(hang, d.path().join("tasks")).with_cancel(tok.clone());
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tok.cancel();
        });
        let st = tokio::time::timeout(Duration::from_secs(5), t.run(spec))
            .await
            .unwrap()
            .unwrap();
        canceller.await.unwrap();
        assert_eq!(st.status, TaskStatus::Cancelled);
    }

    fn one_step_plan() -> &'static str {
        r#"{"steps":[{"title":"A","instructions":"do a","validate":"true"}]}"#
    }

    #[tokio::test]
    async fn test_command_verifies_each_step_and_fails_it_otherwise() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        spec.max_retries = 0;
        spec.max_replans = 0;
        let fake = FakeRunner::new(vec![Ok(one_step_plan()), Ok("did a")]);
        let t = TaskRunner::new(fake, d.path().join("tasks"))
            .with_test_command(Some(vec!["true".into()]));
        let st = t.run(spec.clone()).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        assert_eq!(st.steps[0].verification.as_deref(), Some("passed"));
        assert!(st.summary().contains("1 verified"), "{}", st.summary());

        let fake = FakeRunner::new(vec![Ok(one_step_plan()), Ok("did a")]);
        let t = TaskRunner::new(fake, d.path().join("tasks"))
            .with_test_command(Some(vec!["false".into()]));
        let st = t.run(spec.clone()).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert_eq!(st.steps[0].verification.as_deref(), Some("failed"));
        assert!(st
            .error
            .as_deref()
            .unwrap()
            .contains("test command `false`"));

        // --no-test records skipped; no command records not_configured.
        let fake = FakeRunner::new(vec![Ok(one_step_plan()), Ok("did a")]);
        let t = TaskRunner::new(fake, d.path().join("tasks"))
            .with_test_command(Some(vec!["false".into()]))
            .with_no_test(true);
        let st = t.run(spec.clone()).await.unwrap();
        assert_eq!(
            (st.status, st.steps[0].verification.as_deref()),
            (TaskStatus::Done, Some("skipped"))
        );
        let fake = FakeRunner::new(vec![Ok(one_step_plan()), Ok("did a")]);
        let t = TaskRunner::new(fake, d.path().join("tasks")).with_test_command(None);
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.steps[0].verification.as_deref(), Some("not_configured"));
    }

    #[tokio::test]
    async fn required_verification_is_checked_before_step_one() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let fake = FakeRunner::new(vec![]);
        let t = TaskRunner::new(fake.clone(), d.path().join("tasks"))
            .with_test_command(None)
            .with_require_verification(true);
        let st = t.run(spec.clone()).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert!(st
            .error
            .as_deref()
            .unwrap()
            .contains("verification is required"));
        assert!(fake.calls().is_empty(), "nothing ran");
        // A program that does not exist fails at the start too.
        let t = TaskRunner::new(fake.clone(), d.path().join("tasks"))
            .with_test_command(Some(vec!["definitely-not-a-program-xyz".into()]));
        let st = t.run(spec.clone()).await.unwrap();
        assert!(st.error.as_deref().unwrap().contains("was not found"));
        // --no-test with required verification leaves nothing to run.
        let t = TaskRunner::new(fake, d.path().join("tasks"))
            .with_test_command(Some(vec!["true".into()]))
            .with_require_verification(true)
            .with_no_test(true);
        assert_eq!(t.run(spec).await.unwrap().status, TaskStatus::Failed);
    }

    #[test]
    fn options_trailer_detection() {
        assert_eq!(
            needs_input("Which db?\n[OPTIONS: pg | sqlite]").as_deref(),
            Some("Which db?")
        );
        assert!(needs_input("done, all good").is_none());
        assert!(needs_input("[OPTIONS: not at the end] and more").is_none());
    }

    #[tokio::test]
    async fn options_trailer_pauses_the_run_waiting_on_input() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let fake = FakeRunner::new(vec![
            Ok(one_step_plan()),
            Ok("Which db?\n[OPTIONS: pg | sqlite]"),
        ]);
        let t = TaskRunner::new(fake, d.path().join("tasks")).with_test_command(None);
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Paused);
        assert_eq!(st.error.as_deref(), Some("Waiting on input: Which db?"));
        assert_eq!(
            (st.steps[0].status, st.steps[0].attempts),
            (StepStatus::Pending, 0)
        );
    }

    #[tokio::test]
    async fn file_approvals_gate_a_step_and_denial_pauses() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("tasks");
        let plan = r#"{"steps":[{"title":"danger","instructions":"rm","validate":"true","requires_approval":true}]}"#;
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let asked = Arc::new(std::sync::Mutex::new(vec![]));
        let a2 = asked.clone();
        let gate = file_approval(
            dir.clone(),
            Duration::from_secs(5),
            Arc::new(move |m| a2.lock().unwrap().push(m.to_string())),
        );
        let fake = FakeRunner::new(vec![Ok(plan)]);
        let t = Arc::new(
            TaskRunner::new(fake, dir.clone())
                .with_test_command(None)
                .with_approval(gate.clone()),
        );
        let (t2, s2) = (t.clone(), spec.clone());
        let run = tokio::spawn(async move { t2.run(s2).await.unwrap() });
        let (id, n) = loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some((id, n, title)) = pending_approvals(&dir).into_iter().next() {
                assert_eq!(title, "danger");
                break (id, n);
            }
        };
        decide_approval(&dir, &id, n, false).unwrap();
        let st = run.await.unwrap();
        assert_eq!(st.status, TaskStatus::Paused);
        assert!(st.error.as_deref().unwrap().contains("approval denied"));
        assert!(asked.lock().unwrap()[0].contains("task approve"));
        assert!(
            decide_approval(&dir, &id, n, true).is_err(),
            "nothing waits any more"
        );

        // Resume asks again; this time approve.
        let fake = FakeRunner::new(vec![Ok("did it")]);
        let t = Arc::new(
            TaskRunner::new(fake, dir.clone())
                .with_test_command(None)
                .with_approval(gate),
        );
        let (t2, id2) = (t.clone(), id.clone());
        let run = tokio::spawn(async move { t2.resume(&id2).await.unwrap() });
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if !pending_approvals(&dir).is_empty() {
                break;
            }
        }
        decide_approval(&dir, &id, n, true).unwrap();
        assert_eq!(run.await.unwrap().status, TaskStatus::Done);
    }

    #[tokio::test]
    async fn fresh_resume_resets_steps_and_progress_file_is_written() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let fake = FakeRunner::new(vec![Ok(one_step_plan()), Ok("did a")]);
        let t = TaskRunner::new(fake, d.path().join("tasks")).with_test_command(None);
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Done);
        let md = std::fs::read_to_string(d.path().join("TASK_PROGRESS.md")).unwrap();
        assert!(md.contains("[x] Passed - step 1: A"), "{md}");
        // Force the run back to a resumable state, then reset everything.
        let mut cur = t.status(&st.id).unwrap();
        cur.status = TaskStatus::Failed;
        t.save(&mut cur).unwrap();
        let fake = FakeRunner::new(vec![Ok("again")]);
        let t2 = TaskRunner::new(fake.clone(), d.path().join("tasks")).with_test_command(None);
        let st2 = t2.resume_with(&st.id, true).await.unwrap();
        assert_eq!(st2.status, TaskStatus::Done);
        assert_eq!(st2.steps[0].result.as_deref(), Some("again"));
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn milestones_are_notified() {
        let d = tempfile::tempdir().unwrap();
        let mut spec = TaskSpec::new("g", d.path());
        spec.git = Some(false);
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let s2 = seen.clone();
        let fake = FakeRunner::new(vec![Ok(one_step_plan()), Ok("did a")]);
        let t = TaskRunner::new(fake, d.path().join("tasks"))
            .with_test_command(None)
            .with_notify(Arc::new(move |title, _, fail| {
                s2.lock().unwrap().push((title.to_string(), fail))
            }));
        t.run(spec).await.unwrap();
        let titles: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect();
        assert_eq!(
            titles,
            vec![
                "Task started",
                "Plan ready",
                "Done: Task 1/1",
                "Task completed"
            ]
        );
    }

    // ---- run-level safety bounds ---------------------------------------------------------

    fn no_git(d: &Path) -> TaskSpec {
        let mut spec = TaskSpec::new("g", d);
        spec.git = Some(false);
        spec
    }

    #[tokio::test]
    async fn watchdog_cancels_a_stalled_turn_and_the_step_fails() {
        let d = tempfile::tempdir().unwrap();
        let hang = Arc::new(Hang {
            plan: PLAN2,
            hang_from: 1,
            calls: Default::default(),
            cancelled: Default::default(),
        });
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let seen2 = seen.clone();
        let t = TaskRunner::new(hang.clone(), d.path().join("tasks"))
            .with_limits(Limits {
                stall: Some(Duration::from_millis(300)),
                ..Limits::default()
            })
            .with_notify(Arc::new(move |t: &str, _b: &str, _f: bool| {
                seen2.lock().unwrap().push(t.to_string())
            }));
        let mut spec = no_git(d.path());
        spec.max_retries = 0;
        spec.max_replans = 0;
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert!(
            st.error.unwrap().contains("Watchdog"),
            "stall is a step failure"
        );
        assert_eq!(hang.cancelled.lock().unwrap().len(), 1);
        let titles = seen.lock().unwrap().clone();
        assert!(
            titles.iter().any(|t| t == "Warning: Task may be stalled"),
            "{titles:?}"
        );
        assert!(
            titles
                .iter()
                .any(|t| t == "Watchdog: cancelling stalled task"),
            "{titles:?}"
        );
    }

    struct Spender;
    #[async_trait::async_trait]
    impl AgentRunner for Spender {
        async fn run(&self, _: &str, p: &str, _: Option<String>) -> Result<String> {
            // The judge prompt asks for PASS/FAIL; anything else is the planner or a worker.
            Ok(if p.contains("PASS") {
                "PASS".into()
            } else {
                PLAN2.into()
            })
        }
        async fn run_full(
            &self,
            a: &str,
            p: &str,
            s: Option<String>,
            _c: &Path,
        ) -> Result<crate::cron::TurnOutcome> {
            Ok(crate::cron::TurnOutcome {
                text: self.run(a, p, s).await?,
                stop_reason: None,
                tokens: Some(100),
            })
        }
    }

    #[tokio::test]
    async fn token_budget_stops_the_run_with_a_typed_error() {
        let d = tempfile::tempdir().unwrap();
        let t = TaskRunner::new(Arc::new(Spender), d.path().join("tasks")).with_limits(Limits {
            token_budget: 150,
            ..Limits::default()
        });
        let st = t.run(no_git(d.path())).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed, "{:?}", st.error);
        let e = st.error.unwrap();
        assert!(
            e.contains("Token budget exceeded") && e.contains("of 150"),
            "{e}"
        );
        assert!(t.tokens_used() >= 150);
    }

    #[tokio::test]
    async fn step_cap_blocks_replanning_and_the_run_timeout_stops_a_run() {
        let d = tempfile::tempdir().unwrap();
        // plan, step 1 attempt, judge FAIL: would replan, but the cap (2 steps) blocks it.
        let fake = FakeRunner::new(vec![Ok(PLAN2), Ok("x"), Ok("FAIL: no")]);
        let t = tr(&fake, d.path()).with_limits(Limits {
            max_total_steps: 2,
            ..Limits::default()
        });
        let mut spec = no_git(d.path());
        spec.max_retries = 0;
        spec.max_replans = 1;
        let st = t.run(spec).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert_eq!(st.replans, 0, "no replan was spent");
        assert!(st.error.unwrap().contains("failed"));
        assert_eq!(fake.calls().len(), 3, "no planner call for a replan");

        // Wall clock: a zero-length budget stops the run before its first step.
        let d2 = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![Ok(PLAN2)]);
        let t = tr(&fake, d2.path()).with_limits(Limits {
            run_timeout: Some(Duration::from_nanos(1)),
            ..Limits::default()
        });
        let st = t.run(no_git(d2.path())).await.unwrap();
        assert_eq!(st.status, TaskStatus::Failed);
        assert!(st.error.unwrap().contains("timed out"));
    }

    #[tokio::test]
    async fn background_start_returns_an_id_and_enforces_the_concurrency_cap() {
        let d = tempfile::tempdir().unwrap();
        let hang = Arc::new(Hang {
            plan: PLAN2,
            hang_from: 1,
            calls: Default::default(),
            cancelled: Default::default(),
        });
        let t = Arc::new(
            TaskRunner::new(hang, d.path().join("tasks")).with_limits(Limits {
                max_concurrent_runs: 1,
                ..Limits::default()
            }),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = t
            .start(
                no_git(d.path()),
                Some(Box::new(move |st: &TaskState| {
                    let _ = tx.send(st.status);
                })),
            )
            .unwrap();
        assert!(
            t.status(&id).is_ok(),
            "state is on disk before start returns"
        );
        let e = t.start(no_git(d.path()), None).unwrap_err().to_string();
        assert!(e.contains("limit 1"), "{e}");
        // The run can be cancelled by id; the completion hook then fires.
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if t.status(&id)
                .unwrap()
                .steps
                .iter()
                .any(|x| x.status == StepStatus::Running)
            {
                break;
            }
        }
        t.request(&id, Control::Cancel).unwrap();
        let fin = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fin, TaskStatus::Cancelled);
        // A slot is free again.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let id2 = t.start(no_git(d.path()), None).unwrap();
        t.request(&id2, Control::Cancel).ok();
    }
}
