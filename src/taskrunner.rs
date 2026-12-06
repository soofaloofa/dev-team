//! Task runner: spec -> plan (LLM -> JSON steps) -> execute each step in its own session ->
//! validate (shell command or LLM judge) -> retry / replan -> checkpoint; resumable.
use crate::cron::AgentRunner;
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Planning,
    Running,
    Done,
    Failed,
    /// Stopped at an approval gate that was denied; `resume` asks again.
    Paused,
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
}

impl TaskState {
    pub fn summary(&self) -> String {
        let done = self
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        format!(
            "{} [{:?}] {}/{} steps done{}",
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

pub struct TaskRunner {
    runner: Arc<dyn AgentRunner>,
    dir: PathBuf,
    progress: Option<Progress>,
    cmd_timeout: Duration,
    approval: Option<ApprovalFn>,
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
}

/// Outcome of running one step.
enum StepResult {
    Passed,
    /// Attempts used up (or a loop was detected): the plan may be regenerated.
    Exhausted,
    /// Approval was denied: the run pauses.
    Paused(String),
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
        }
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
        };
        let _run_lock = self.run_lock(&st.id)?;
        self.save(&mut st)?;
        self.drive(&mut st).await?;
        Ok(st)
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
        let found = self.status(id)?;
        let _run_lock = self.run_lock(&found.id)?;
        // Re-read under the lock: the previous driver may have just finished.
        let mut st = self.status(&found.id)?;
        if st.status == TaskStatus::Done {
            return Ok(st);
        }
        for s in st.steps.iter_mut() {
            if s.status == StepStatus::Running {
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

    async fn drive_inner(&self, st: &mut TaskState) -> Result<()> {
        if st.steps.is_empty() {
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
        }
        st.status = TaskStatus::Running;
        self.save(st)?;
        while let Some(idx) = st
            .steps
            .iter()
            .position(|s| s.status == StepStatus::Pending)
        {
            match self.run_step(st, idx).await? {
                StepResult::Passed => continue,
                StepResult::Paused(why) => {
                    st.steps[idx].status = StepStatus::Pending;
                    st.steps[idx].attempts = 0;
                    st.status = TaskStatus::Paused;
                    st.error = Some(why);
                    self.save(st)?;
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
            if st.replans < st.spec.max_replans {
                st.replans += 1;
                let failure = st.steps[idx].last_error.clone().unwrap_or_default();
                self.say(&format!(
                    "step {} failed; replanning ({}/{})",
                    st.steps[idx].n, st.replans, st.spec.max_replans
                ));
                match self.plan(st, Some((idx, failure))).await {
                    Ok(p) => {
                        let next = st.steps.iter().map(|s| s.n).max().unwrap_or(0) + 1;
                        // Drop the still-pending tail; the old failed step stays as history.
                        st.steps.retain(|s| s.status != StepStatus::Pending);
                        let mut new = self.make_steps(&st.id, next, p);
                        st.steps.append(&mut new);
                        self.save(st)?;
                        continue;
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
        st.status = TaskStatus::Done;
        self.save(st)?;
        self.say("task complete");
        Ok(())
    }

    fn make_steps(&self, id: &str, first_n: u32, plan: Vec<PlanStep>) -> Vec<Step> {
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
            "Break the work into small, independently verifiable steps. Reply with ONLY JSON of the form:\n{\"steps\":[{\"title\":\"short title\",\"instructions\":\"what to do\",\"validate\":\"optional shell command that exits 0 on success\"}]}\n",
        );
        let mut last_err = anyhow!("no attempt");
        for attempt in 0..2 {
            let p = if attempt == 0 {
                prompt.clone()
            } else {
                format!("{prompt}\nYour previous reply was not valid ({last_err}). Reply with ONLY the JSON object.")
            };
            let session = format!("{}-plan{}", st.id, st.replans);
            match self
                .runner
                .run_in(&st.spec.agent, &p, Some(session), &Self::exec_cwd(st))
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
            }]);
        }
        Err(last_err)
    }

    /// Run one step: approval gate, then attempts (each: agent turn, git commit, validation,
    /// revert on failure), with loop detection across identical failures.
    async fn run_step(&self, st: &mut TaskState, idx: usize) -> Result<StepResult> {
        let max_attempts = st.spec.max_retries + 1;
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
            let mut committed: Option<String> = None;
            let outcome: Result<(), String> = match self
                .runner
                .run_in(&st.spec.agent, &prompt, Some(step.session.clone()), &cwd)
                .await
            {
                Err(e) => Err(format!("agent error: {e:#}")),
                Ok(reply) => {
                    st.steps[idx].result = Some(reply.clone());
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
                    self.validate(st, idx, is_last, &reply, diff.as_deref())
                        .await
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
        let cmd = step.validate.clone().or_else(|| {
            if is_last {
                st.spec.validate.clone()
            } else {
                None
            }
        });
        if let Some(cmd) = cmd {
            return self.run_command(&cmd, &cwd).await;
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
        match self
            .runner
            .run_in(&st.spec.agent, &prompt, Some(session), &cwd)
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
        let fut = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(cwd)
            .kill_on_drop(true)
            .output();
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
        assert_eq!(st.steps.len(), 2);
        assert_eq!(st.steps[0].status, StepStatus::Failed);
        assert_eq!(st.steps[0].last_error.as_deref(), Some("judge: still no"));
        assert_eq!(st.steps[1].n, 3);
        assert_eq!(st.steps[1].title, "C");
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
}
