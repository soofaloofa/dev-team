//! Task runner: spec -> plan (LLM -> JSON steps) -> execute each step in its own session ->
//! validate (shell command or LLM judge) -> retry / replan -> checkpoint; resumable.
use crate::cron::AgentRunner;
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Planning,
    Running,
    Done,
    Failed,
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

pub struct TaskRunner {
    runner: Arc<dyn AgentRunner>,
    dir: PathBuf,
    progress: Option<Progress>,
    cmd_timeout: Duration,
}

#[derive(Debug, Deserialize)]
struct PlanStep {
    title: String,
    instructions: String,
    validate: Option<String>,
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
                PlanStep {
                    title,
                    instructions,
                    validate,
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
        };
        self.save(&mut st)?;
        self.drive(&mut st).await?;
        Ok(st)
    }

    /// Continue a checkpointed task: interrupted steps return to pending, finished steps are kept.
    pub async fn resume(&self, id: &str) -> Result<TaskState> {
        let mut st = self.status(id)?;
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

    async fn drive(&self, st: &mut TaskState) -> Result<()> {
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
        loop {
            let Some(idx) = st
                .steps
                .iter()
                .position(|s| s.status == StepStatus::Pending)
            else {
                break;
            };
            if self.run_step(st, idx).await? {
                continue;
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
            st.spec.cwd.display(),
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
                .run_in(&st.spec.agent, &p, Some(session), &st.spec.cwd)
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
            }]);
        }
        Err(last_err)
    }

    /// Returns Ok(true) when the step passed, Ok(false) when its attempts are exhausted.
    async fn run_step(&self, st: &mut TaskState, idx: usize) -> Result<bool> {
        let max_attempts = st.spec.max_retries + 1;
        st.steps[idx].status = StepStatus::Running;
        self.save(st)?;
        while st.steps[idx].attempts < max_attempts {
            st.steps[idx].attempts += 1;
            let step = st.steps[idx].clone();
            self.say(&format!(
                "step {} '{}' attempt {}/{}",
                step.n, step.title, step.attempts, max_attempts
            ));
            let prompt = if let Some(err) = step.last_error.as_ref().filter(|_| step.attempts > 1) {
                format!(
                    "Your previous attempt at this step did not pass validation:\n{err}\n\nFix the problem and complete the step:\n{}",
                    step.instructions
                )
            } else {
                format!(
                    "Overall goal:\n{}\n\nCompleted so far:\n{}\n\nYour current step ({} of {}): {}\n\n{}\n\nWork in {}. When done, briefly state what you did.",
                    st.spec.goal,
                    Self::done_summary(st),
                    step.n,
                    st.steps.len(),
                    step.title,
                    step.instructions,
                    st.spec.cwd.display()
                )
            };
            let outcome: Result<(), String> = match self
                .runner
                .run_in(
                    &st.spec.agent,
                    &prompt,
                    Some(step.session.clone()),
                    &st.spec.cwd,
                )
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
                    self.validate(st, idx, is_last, &reply).await
                }
            };
            match outcome {
                Ok(()) => {
                    st.steps[idx].status = StepStatus::Done;
                    st.steps[idx].last_error = None;
                    self.save(st)?;
                    return Ok(true);
                }
                Err(e) => {
                    self.say(&format!(
                        "step {} validation failed: {}",
                        step.n,
                        tail(&e, 200)
                    ));
                    st.steps[idx].last_error = Some(e);
                    self.save(st)?;
                }
            }
        }
        st.steps[idx].status = StepStatus::Failed;
        self.save(st)?;
        Ok(false)
    }

    async fn validate(
        &self,
        st: &TaskState,
        idx: usize,
        is_last: bool,
        reply: &str,
    ) -> Result<(), String> {
        let step = &st.steps[idx];
        let cmd = step.validate.clone().or_else(|| {
            if is_last {
                st.spec.validate.clone()
            } else {
                None
            }
        });
        if let Some(cmd) = cmd {
            return self.run_command(&cmd, &st.spec.cwd).await;
        }
        let prompt = format!(
            "You are a strict reviewer. Judge whether this step was completed correctly.\n\nGoal:\n{}\n\nStep: {}\n{}\n\nWorker report:\n{}\n\nInspect the working directory if needed. Reply on the first line with exactly `PASS` or `FAIL: <reason>`.",
            st.spec.goal, step.title, step.instructions, tail(reply, 4000)
        );
        // Judge runs in its own throwaway session so it cannot be biased by the worker's context.
        let session = format!("{}-judge{}-{}", st.id, step.n, step.attempts);
        match self
            .runner
            .run_in(&st.spec.agent, &prompt, Some(session), &st.spec.cwd)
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
}
