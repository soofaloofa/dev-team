//! Scheduler: jobs stored in `cron.json` (file-locked), schedules `every 30m` | `at <time>` | cron expr.
//!
//! The scheduler never talks to the engine directly; it only needs an [`AgentRunner`].
use crate::store::{atomic_write, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration as CDuration, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// Minimal capability the engine provides to cron, tasks and the MCP server.
/// `session` is a stable session id the engine may create/continue (None = ephemeral).
#[async_trait]
pub trait AgentRunner: Send + Sync {
    async fn run(&self, agent: &str, prompt: &str, session: Option<String>) -> Result<String>;

    /// Like `run`, but a newly created session works in `cwd`. Runners that cannot honour a
    /// working directory fall back to `run`.
    async fn run_in(
        &self,
        agent: &str,
        prompt: &str,
        session: Option<String>,
        _cwd: &std::path::Path,
    ) -> Result<String> {
        self.run(agent, prompt, session).await
    }
}

/// Resolve `id` to an index: exact id first, else a unique non-empty prefix.
fn resolve_idx(jobs: &[Job], id: &str) -> Result<Option<usize>> {
    let id = id.trim();
    if id.is_empty() {
        bail!("job id must not be empty");
    }
    if let Some(i) = jobs.iter().position(|j| j.id == id) {
        return Ok(Some(i));
    }
    let hits: Vec<usize> = (0..jobs.len())
        .filter(|&i| jobs[i].id.starts_with(id))
        .collect();
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0])),
        _ => bail!("job id prefix '{id}' is ambiguous"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    Every(CDuration),
    At(DateTime<Utc>),
    /// Normalized 6/7-field expression for the `cron` crate (local time).
    Cron(String),
}

fn parse_duration(s: &str) -> Result<CDuration> {
    let s = s.trim().to_lowercase().replace(' ', "");
    if s.is_empty() {
        bail!("empty interval");
    }
    let mut total = 0i64;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            let n: i64 = num.parse().map_err(|_| anyhow!("bad interval '{s}'"))?;
            num.clear();
            total += n * match c {
                's' => 1,
                'm' => 60,
                'h' => 3600,
                'd' => 86400,
                'w' => 604800,
                _ => bail!("bad interval unit '{c}' in '{s}'"),
            };
        }
    }
    if !num.is_empty() {
        bail!("interval '{s}' is missing a unit (s/m/h/d/w)");
    }
    if total <= 0 {
        bail!("interval must be positive");
    }
    Ok(CDuration::seconds(total))
}

fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Ok(d.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(l) = Local.from_local_datetime(&n).earliest() {
                return Ok(l.with_timezone(&Utc));
            }
        }
    }
    bail!("cannot parse time '{s}' (use RFC3339 or 'YYYY-MM-DD HH:MM' local)")
}

fn normalize_cron(expr: &str) -> String {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() == 5 {
        format!("0 {}", parts.join(" "))
    } else {
        parts.join(" ")
    }
}

impl Schedule {
    pub fn parse(s: &str) -> Result<Self> {
        let t = s.trim();
        let low = t.to_lowercase();
        if let Some(rest) = low
            .strip_prefix("every ")
            .or_else(|| low.strip_prefix("every"))
        {
            return Ok(Schedule::Every(parse_duration(rest)?));
        }
        if low.starts_with("at ") {
            return Ok(Schedule::At(parse_time(&t[3..])?));
        }
        let norm = normalize_cron(t);
        cron::Schedule::from_str(&norm).map_err(|e| anyhow!("invalid schedule '{t}': {e}"))?;
        Ok(Schedule::Cron(norm))
    }

    /// First fire time strictly after `after`. `At` yields its time only if later than `after`.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Schedule::Every(d) => Some(after + *d),
            Schedule::At(t) => (*t > after).then_some(*t),
            Schedule::Cron(e) => {
                let s = cron::Schedule::from_str(e).ok()?;
                s.after(&after.with_timezone(&Local))
                    .next()
                    .map(|d| d.with_timezone(&Utc))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Job {
    pub id: String,
    /// Raw schedule string as entered.
    pub schedule: String,
    #[serde(default = "default_agent")]
    pub agent: String,
    #[serde(default)]
    pub prompt: String,
    /// If set, run this shell command instead of an agent turn.
    #[serde(default)]
    pub command: Option<String>,
    pub cwd: PathBuf,
    #[serde(default = "yes")]
    pub enabled: bool,
    pub created: DateTime<Utc>,
    #[serde(default)]
    pub last_run: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_status: Option<String>,
}

fn default_agent() -> String {
    "dev-team".into()
}
fn yes() -> bool {
    true
}

impl Job {
    pub fn parsed_schedule(&self) -> Result<Schedule> {
        Schedule::parse(&self.schedule)
    }
    /// Next time this job should fire, or None (disabled / finished one-shot / bad schedule).
    pub fn next_run(&self) -> Option<DateTime<Utc>> {
        if !self.enabled {
            return None;
        }
        let s = self.parsed_schedule().ok()?;
        match &s {
            Schedule::At(t) => self.last_run.is_none().then_some(*t),
            _ => s.next_after(self.last_run.unwrap_or(self.created)),
        }
    }
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.next_run().is_some_and(|t| t <= now)
    }
}

#[derive(Debug, Clone, Default)]
pub struct NewJob {
    pub schedule: String,
    pub agent: Option<String>,
    pub prompt: String,
    pub command: Option<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct RunRecord {
    pub job_id: String,
    pub ok: bool,
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct CronStore {
    file: PathBuf,
}

const MAX_STATUS: usize = 200;

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

impl CronStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::cron_file())
    }
    pub fn path(&self) -> &Path {
        &self.file
    }

    fn load(&self) -> Result<Vec<Job>> {
        match std::fs::read_to_string(&self.file) {
            Ok(s) if s.trim().is_empty() => Ok(vec![]),
            Ok(s) => {
                serde_json::from_str(&s).with_context(|| format!("parse {}", self.file.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, jobs: &[Job]) -> Result<()> {
        atomic_write(&self.file, serde_json::to_string_pretty(jobs)?.as_bytes())
    }
    /// Locked read-modify-write.
    fn update<T>(&self, f: impl FnOnce(&mut Vec<Job>) -> Result<T>) -> Result<T> {
        let _g = FileLock::acquire(&self.file)?;
        let mut jobs = self.load()?;
        let out = f(&mut jobs)?;
        self.save(&jobs)?;
        Ok(out)
    }

    pub fn list(&self) -> Result<Vec<Job>> {
        let _g = FileLock::acquire(&self.file)?;
        self.load()
    }

    pub fn add(&self, n: NewJob) -> Result<Job> {
        Schedule::parse(&n.schedule)?;
        if n.command.is_none() && n.prompt.trim().is_empty() {
            bail!("job needs a prompt or a command");
        }
        let cwd = match n.cwd {
            Some(c) => c,
            None => std::env::current_dir()?,
        };
        let job = Job {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            schedule: n.schedule.trim().to_string(),
            agent: n.agent.unwrap_or_else(default_agent),
            prompt: n.prompt,
            command: n.command,
            cwd,
            enabled: true,
            created: Utc::now(),
            last_run: None,
            last_status: None,
        };
        let j = job.clone();
        self.update(move |jobs| {
            jobs.push(job);
            Ok(())
        })?;
        Ok(j)
    }

    /// Remove by id or unique id prefix.
    pub fn remove(&self, id: &str) -> Result<bool> {
        self.update(|jobs| match resolve_idx(jobs, id)? {
            Some(i) => {
                jobs.remove(i);
                Ok(true)
            }
            None => Ok(false),
        })
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        self.update(|jobs| match resolve_idx(jobs, id)? {
            Some(i) => {
                jobs[i].enabled = enabled;
                Ok(true)
            }
            None => Ok(false),
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Job>> {
        let jobs = self.list()?;
        Ok(resolve_idx(&jobs, id)?.map(|i| jobs[i].clone()))
    }

    /// Atomically claim all due jobs (stamp `last_run`, disable finished one-shots) so concurrent
    /// schedulers/processes never run the same firing twice.
    fn claim_due(&self, now: DateTime<Utc>) -> Result<Vec<Job>> {
        self.update(|jobs| {
            let mut claimed = vec![];
            for j in jobs.iter_mut() {
                // Never start a second copy of a job that is still running (stale after 2h).
                let busy = j.last_status.as_deref() == Some("running")
                    && j.last_run
                        .map(|t| now - t < CDuration::hours(2))
                        .unwrap_or(false);
                if !busy && j.is_due(now) {
                    let was_at = matches!(j.parsed_schedule(), Ok(Schedule::At(_)));
                    j.last_run = Some(now);
                    j.last_status = Some("running".into());
                    claimed.push(j.clone());
                    if was_at {
                        j.enabled = false;
                    }
                }
            }
            Ok(claimed)
        })
    }

    fn record(&self, id: &str, status: String) -> Result<()> {
        self.update(|jobs| {
            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                j.last_status = Some(status);
            }
            Ok(())
        })
    }

    /// Run every job due at `now` (concurrently) and record the outcome.
    pub async fn run_due(
        &self,
        now: DateTime<Utc>,
        runner: &Arc<dyn AgentRunner>,
    ) -> Result<Vec<RunRecord>> {
        let claimed = self.claim_due(now)?;
        let futs = claimed.iter().map(|j| self.execute(j, runner));
        Ok(futures::future::join_all(futs).await)
    }

    /// Force-run one job now regardless of schedule (does not alter `enabled`).
    pub async fn run_now(&self, id: &str, runner: &Arc<dyn AgentRunner>) -> Result<RunRecord> {
        let job = self.get(id)?.ok_or_else(|| anyhow!("no such job '{id}'"))?;
        let now = Utc::now();
        self.update(|jobs| {
            if let Some(j) = jobs.iter_mut().find(|j| j.id == job.id) {
                j.last_run = Some(now);
                j.last_status = Some("running".into());
            }
            Ok(())
        })?;
        Ok(self.execute(&job, runner).await)
    }

    async fn execute(&self, job: &Job, runner: &Arc<dyn AgentRunner>) -> RunRecord {
        let res = run_job_body(job, runner).await;
        let (ok, output) = match res {
            Ok(o) => (true, o),
            Err(e) => (false, format!("{e:#}")),
        };
        let status = format!(
            "{}: {}",
            if ok { "ok" } else { "error" },
            clip(&output, MAX_STATUS)
        );
        if let Err(e) = self.record(&job.id, status) {
            tracing::warn!("cron: failed to record status for {}: {e:#}", job.id);
        }
        RunRecord {
            job_id: job.id.clone(),
            ok,
            output,
        }
    }
}

async fn run_job_body(job: &Job, runner: &Arc<dyn AgentRunner>) -> Result<String> {
    if let Some(cmd) = &job.command {
        let out = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(&job.cwd)
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("spawn `{cmd}`"))?;
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        if !out.status.success() {
            bail!("exit {}: {}", out.status.code().unwrap_or(-1), text.trim());
        }
        return Ok(text);
    }
    let session = format!("cron-{}-{}", job.id, Utc::now().format("%Y%m%d%H%M%S"));
    runner
        .run_in(&job.agent, &job.prompt, Some(session), &job.cwd)
        .await
}

/// Scheduler loop used by `dev-team gateway`: every `tick` write a heartbeat file next to the job
/// file and run due jobs. Returns when `stop` flips to true (or its sender is dropped).
pub async fn run_scheduler(
    store: CronStore,
    runner: Arc<dyn AgentRunner>,
    tick: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let hb = store.path().with_file_name("heartbeat");
    // Due jobs run in the background so a long job never blocks the heartbeat, other jobs or shutdown.
    let mut running = tokio::task::JoinSet::new();
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let _ = atomic_write(&hb, Utc::now().to_rfc3339().as_bytes());
        let (s, r) = (store.clone(), runner.clone());
        let now = Utc::now();
        running.spawn(async move { s.run_due(now, &r).await });
        while let Some(joined) = running.try_join_next() {
            match joined {
                Ok(Ok(rs)) => {
                    for r in rs {
                        tracing::info!(
                            "cron job {} {}",
                            r.job_id,
                            if r.ok { "ok" } else { "failed" }
                        );
                    }
                }
                Ok(Err(e)) => tracing::warn!("cron tick failed: {e:#}"),
                Err(e) => tracing::warn!("cron task aborted: {e}"),
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(tick) => {}
            r = stop.changed() => { if r.is_err() || *stop.borrow() { return Ok(()); } }
        }
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use std::sync::Mutex;

    /// Records calls; replies come from a script or a default echo.
    pub struct FakeRunner {
        pub calls: Mutex<Vec<(String, String, Option<String>)>>,
        pub replies: Mutex<std::collections::VecDeque<Result<String, String>>>,
    }
    impl FakeRunner {
        pub fn new(replies: Vec<Result<&str, &str>>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(vec![]),
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .map(|r| r.map(String::from).map_err(String::from))
                        .collect(),
                ),
            })
        }
        pub fn calls(&self) -> Vec<(String, String, Option<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl AgentRunner for FakeRunner {
        async fn run(&self, agent: &str, prompt: &str, session: Option<String>) -> Result<String> {
            self.calls
                .lock()
                .unwrap()
                .push((agent.into(), prompt.into(), session));
            match self.replies.lock().unwrap().pop_front() {
                Some(Ok(s)) => Ok(s),
                Some(Err(e)) => Err(anyhow!(e)),
                None => Ok(format!("echo: {prompt}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::FakeRunner;
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn parse_schedules() {
        assert_eq!(
            Schedule::parse("every 30m").unwrap(),
            Schedule::Every(CDuration::minutes(30))
        );
        assert_eq!(
            Schedule::parse("every 1h30m").unwrap(),
            Schedule::Every(CDuration::minutes(90))
        );
        assert_eq!(
            Schedule::parse("Every 2d").unwrap(),
            Schedule::Every(CDuration::days(2))
        );
        assert!(Schedule::parse("every 30").is_err());
        assert!(Schedule::parse("every 0m").is_err());
        assert!(Schedule::parse("every x").is_err());
        assert_eq!(
            Schedule::parse("at 2030-01-02T03:04:05Z").unwrap(),
            Schedule::At(t("2030-01-02T03:04:05Z"))
        );
        assert!(matches!(
            Schedule::parse("at 2030-01-02 03:04").unwrap(),
            Schedule::At(_)
        ));
        assert!(Schedule::parse("at nonsense").is_err());
        assert_eq!(
            Schedule::parse("*/5 * * * *").unwrap(),
            Schedule::Cron("0 */5 * * * *".into())
        );
        assert!(matches!(
            Schedule::parse("0 0 9 * * Mon-Fri").unwrap(),
            Schedule::Cron(_)
        ));
        assert!(Schedule::parse("not a schedule").is_err());
    }

    #[test]
    fn next_after_variants() {
        let base = t("2030-01-01T00:00:00Z");
        assert_eq!(
            Schedule::Every(CDuration::minutes(5)).next_after(base),
            Some(t("2030-01-01T00:05:00Z"))
        );
        let at = Schedule::At(t("2030-01-01T10:00:00Z"));
        assert_eq!(at.next_after(base), Some(t("2030-01-01T10:00:00Z")));
        assert_eq!(at.next_after(t("2030-01-02T00:00:00Z")), None);
        let c = Schedule::parse("*/10 * * * *").unwrap();
        let n = c.next_after(base).unwrap();
        assert!(n > base && n - base <= CDuration::minutes(10));
    }

    fn job(schedule: &str, created: &str) -> Job {
        Job {
            id: "abc".into(),
            schedule: schedule.into(),
            agent: "a".into(),
            prompt: "p".into(),
            command: None,
            cwd: PathBuf::from("."),
            enabled: true,
            created: t(created),
            last_run: None,
            last_status: None,
        }
    }

    #[test]
    fn due_logic() {
        let mut j = job("every 10m", "2030-01-01T00:00:00Z");
        assert!(!j.is_due(t("2030-01-01T00:09:59Z")));
        assert!(j.is_due(t("2030-01-01T00:10:00Z")));
        j.last_run = Some(t("2030-01-01T00:10:00Z"));
        assert!(!j.is_due(t("2030-01-01T00:15:00Z")));
        assert!(j.is_due(t("2030-01-01T00:20:00Z")));
        j.enabled = false;
        assert!(!j.is_due(t("2031-01-01T00:00:00Z")));

        let mut a = job("at 2030-01-01T12:00:00Z", "2030-01-01T00:00:00Z");
        assert!(!a.is_due(t("2030-01-01T11:59:00Z")));
        assert!(a.is_due(t("2030-01-01T12:00:01Z")));
        a.last_run = Some(t("2030-01-01T12:00:01Z"));
        assert!(!a.is_due(t("2031-01-01T00:00:00Z")));
    }

    #[test]
    fn store_crud_and_validation() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        assert!(s.list().unwrap().is_empty());
        assert!(s
            .add(NewJob {
                schedule: "bogus".into(),
                prompt: "x".into(),
                ..Default::default()
            })
            .is_err());
        assert!(s
            .add(NewJob {
                schedule: "every 5m".into(),
                ..Default::default()
            })
            .is_err());
        let j = s
            .add(NewJob {
                schedule: "every 5m".into(),
                prompt: "hello".into(),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(j.agent, "dev-team");
        assert_eq!(s.list().unwrap().len(), 1);
        assert!(s.set_enabled(&j.id[..4], false).unwrap());
        assert!(!s.get(&j.id).unwrap().unwrap().enabled);
        assert!(!s.set_enabled("zzzz", true).unwrap());
        assert!(s.remove(&j.id).unwrap());
        assert!(!s.remove(&j.id).unwrap());
    }

    #[test]
    fn concurrent_adds_are_not_lost() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("cron.json");
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    CronStore::new(p)
                        .add(NewJob {
                            schedule: "every 1h".into(),
                            prompt: format!("p{i}"),
                            cwd: Some(".".into()),
                            ..Default::default()
                        })
                        .unwrap();
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(CronStore::new(path).list().unwrap().len(), 8);
    }

    #[tokio::test]
    async fn run_due_runs_agent_and_records() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "do it".into(),
                agent: Some("bot".into()),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![Ok("finished")]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        // Not due yet.
        assert!(s.run_due(Utc::now(), &runner).await.unwrap().is_empty());
        let later = Utc::now() + CDuration::minutes(2);
        let rs = s.run_due(later, &runner).await.unwrap();
        assert_eq!(rs.len(), 1);
        assert!(rs[0].ok);
        let calls = fake.calls();
        assert_eq!(calls[0].0, "bot");
        assert_eq!(calls[0].1, "do it");
        assert!(calls[0]
            .2
            .as_ref()
            .unwrap()
            .starts_with(&format!("cron-{}", j.id)));
        let after = s.get(&j.id).unwrap().unwrap();
        assert_eq!(after.last_run, Some(later));
        assert_eq!(after.last_status.as_deref(), Some("ok: finished"));
        // Same instant again: claimed already, must not rerun.
        assert!(s.run_due(later, &runner).await.unwrap().is_empty());
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn at_job_runs_once_then_disables() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "at 2000-01-01T00:00:00Z".into(),
                prompt: "once".into(),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        assert_eq!(s.run_due(Utc::now(), &runner).await.unwrap().len(), 1);
        assert!(s
            .run_due(Utc::now() + CDuration::days(1), &runner)
            .await
            .unwrap()
            .is_empty());
        assert!(!s.get(&j.id).unwrap().unwrap().enabled);
    }

    #[tokio::test]
    async fn failures_are_recorded_not_propagated() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "x".into(),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> = FakeRunner::new(vec![Err("boom")]);
        let rs = s
            .run_due(Utc::now() + CDuration::minutes(5), &runner)
            .await
            .unwrap();
        assert!(!rs[0].ok);
        assert!(s
            .get(&j.id)
            .unwrap()
            .unwrap()
            .last_status
            .unwrap()
            .starts_with("error: boom"));
    }

    #[tokio::test]
    async fn command_jobs_run_in_cwd() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        s.add(NewJob {
            schedule: "every 1m".into(),
            command: Some("echo hi > out.txt; echo done".into()),
            cwd: Some(d.path().into()),
            ..Default::default()
        })
        .unwrap();
        s.add(NewJob {
            schedule: "every 1m".into(),
            command: Some("exit 3".into()),
            cwd: Some(d.path().into()),
            ..Default::default()
        })
        .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        let rs = s
            .run_due(Utc::now() + CDuration::minutes(2), &runner)
            .await
            .unwrap();
        assert_eq!(rs.iter().filter(|r| r.ok).count(), 1);
        assert_eq!(rs.iter().filter(|r| !r.ok).count(), 1);
        assert!(d.path().join("out.txt").exists());
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn run_now_ignores_schedule() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "every 7d".into(),
                prompt: "now".into(),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> = FakeRunner::new(vec![]);
        let r = s.run_now(&j.id, &runner).await.unwrap();
        assert!(r.ok);
        assert!(s.run_now("nope", &runner).await.is_err());
    }

    #[tokio::test]
    async fn scheduler_loop_ticks_and_stops() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        s.add(NewJob {
            schedule: "at 2000-01-01T00:00:00Z".into(),
            prompt: "boot".into(),
            cwd: Some(d.path().into()),
            ..Default::default()
        })
        .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let h = tokio::spawn(run_scheduler(
            s.clone(),
            runner,
            Duration::from_millis(20),
            rx,
        ));
        tokio::time::sleep(Duration::from_millis(150)).await;
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fake.calls().len(), 1);
        assert!(d.path().join("heartbeat").exists());
    }
}
