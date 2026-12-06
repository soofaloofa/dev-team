//! Scheduler: jobs stored in `cron.json` (file-locked), schedules `every 30m` | `at <time>` | cron expr.
//!
//! The scheduler never talks to the engine directly; it only needs an [`AgentRunner`].
use crate::store::{atomic_write, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration as CDuration, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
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

    /// First fire time strictly after `after`, cron expressions evaluated in local time.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.next_after_in(after, JobTz::Local)
    }

    /// Like [`next_after`](Self::next_after) with cron expressions evaluated in `tz`.
    /// `At` yields its time only if later than `after`.
    pub fn next_after_in(&self, after: DateTime<Utc>, tz: JobTz) -> Option<DateTime<Utc>> {
        match self {
            Schedule::Every(d) => Some(after + *d),
            Schedule::At(t) => (*t > after).then_some(*t),
            Schedule::Cron(e) => {
                let s = cron::Schedule::from_str(e).ok()?;
                match tz {
                    JobTz::Local => s
                        .after(&after.with_timezone(&Local))
                        .next()
                        .map(|d| d.with_timezone(&Utc)),
                    JobTz::Utc => s.after(&after).next(),
                    JobTz::Fixed(o) => s
                        .after(&after.with_timezone(&o))
                        .next()
                        .map(|d| d.with_timezone(&Utc)),
                }
            }
        }
    }

    /// True when a cron expression can never fire (e.g. `0 0 31 2 *`).
    pub fn never_fires(&self) -> bool {
        match self {
            Schedule::Cron(e) => cron::Schedule::from_str(e)
                .map(|s| s.after(&Utc::now()).next().is_none())
                .unwrap_or(true),
            _ => false,
        }
    }
}

/// Zone a job's cron expression and skip dates are evaluated in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JobTz {
    /// The host's zone (follows DST and host changes).
    Local,
    Utc,
    Fixed(FixedOffset),
}

impl JobTz {
    /// Accepts `local` (or empty), `utc`/`z`/`gmt`, `+05:30`, `-0800`, `+2`, `UTC+2`, `GMT-3`.
    /// Named IANA zones are not supported (no tz database dependency).
    pub fn parse(s: &str) -> Result<Self> {
        let t = s.trim();
        let low = t.to_lowercase();
        if low.is_empty() || low == "local" {
            return Ok(JobTz::Local);
        }
        if matches!(low.as_str(), "utc" | "z" | "gmt") {
            return Ok(JobTz::Utc);
        }
        let rest = low
            .strip_prefix("utc")
            .or_else(|| low.strip_prefix("gmt"))
            .unwrap_or(&low);
        let (sign, digits) = match rest.chars().next() {
            Some('+') => (1, &rest[1..]),
            Some('-') => (-1, &rest[1..]),
            _ => bail!("unsupported timezone '{t}' (use local, utc or an offset like +05:30)"),
        };
        let digits: String = digits.chars().filter(|c| *c != ':').collect();
        if digits.is_empty() || digits.len() > 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
            bail!("bad timezone offset '{t}'");
        }
        let (h, m) = if digits.len() <= 2 {
            (digits.parse::<i32>()?, 0)
        } else {
            let split = digits.len() - 2;
            (
                digits[..split].parse::<i32>()?,
                digits[split..].parse::<i32>()?,
            )
        };
        if h > 14 || m > 59 {
            bail!("timezone offset out of range '{t}'");
        }
        FixedOffset::east_opt(sign * (h * 3600 + m * 60))
            .map(JobTz::Fixed)
            .ok_or_else(|| anyhow!("timezone offset out of range '{t}'"))
    }

    /// Calendar date (`YYYY-MM-DD`) of `t` in this zone.
    pub fn date_of(&self, t: DateTime<Utc>) -> String {
        match self {
            JobTz::Local => t.with_timezone(&Local).format("%Y-%m-%d").to_string(),
            JobTz::Utc => t.format("%Y-%m-%d").to_string(),
            JobTz::Fixed(o) => t.with_timezone(o).format("%Y-%m-%d").to_string(),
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
    /// Zone for cron expressions and skip dates: `local` (default), `utc` or a fixed offset.
    #[serde(default)]
    pub timezone: Option<String>,
    /// `YYYY-MM-DD` dates (in the job's zone) on which the job must not fire.
    #[serde(default)]
    pub skip_dates: Vec<String>,
    /// Failed runs in a row; a success resets it.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Auto-pause after this many consecutive failures. None = default (5); 0 = never pause
    /// (the job then backs off instead).
    #[serde(default)]
    pub auto_pause_after_failures: Option<u32>,
    /// True when the scheduler (not a person) disabled the job after repeated failures.
    #[serde(default)]
    pub auto_paused: bool,
    /// Per-run time limit in seconds (default 1800).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

pub const AUTO_PAUSE_DEFAULT: u32 = 5;
pub const DEFAULT_TIMEOUT_SECS: u64 = 1800;
const BACKOFF_BASE_SECS: i64 = 300;
const BACKOFF_MAX_SECS: i64 = 3600;
const HISTORY_PRUNE_BYTES: u64 = 2_000_000;
const HISTORY_KEEP_ROWS: usize = 1000;
const MAX_SKIP_SCAN: usize = 5000;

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
    pub fn tz(&self) -> JobTz {
        self.timezone
            .as_deref()
            .and_then(|t| JobTz::parse(t).ok())
            .unwrap_or(JobTz::Local)
    }
    pub fn auto_pause_limit(&self) -> u32 {
        self.auto_pause_after_failures.unwrap_or(AUTO_PAUSE_DEFAULT)
    }
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS).max(1))
    }
    /// Next time this job should fire, or None (disabled / finished one-shot / bad schedule).
    /// Skip dates are honoured; failure backoff is applied by [`due_at`](Self::due_at).
    pub fn next_run(&self) -> Option<DateTime<Utc>> {
        if !self.enabled {
            return None;
        }
        let s = self.parsed_schedule().ok()?;
        let tz = self.tz();
        let mut cand = match &s {
            Schedule::At(t) => self.last_run.is_none().then_some(*t),
            _ => s.next_after_in(self.last_run.unwrap_or(self.created), tz),
        }?;
        if matches!(s, Schedule::At(_)) {
            return Some(cand);
        }
        for _ in 0..MAX_SKIP_SCAN {
            if !self.skip_dates.contains(&tz.date_of(cand)) {
                return Some(cand);
            }
            cand = s.next_after_in(cand, tz)?;
        }
        None
    }
    /// Epoch before which a repeatedly failing job must not fire. Jobs that auto-pause stop
    /// before this matters; jobs with limit 0 or above the default back off exponentially
    /// (5m doubling, capped at 1h) from the failure that would have paused them.
    pub fn failure_backoff_until(&self) -> Option<DateTime<Utc>> {
        let limit = self.auto_pause_limit();
        if limit != 0 && limit <= AUTO_PAUSE_DEFAULT && !self.enabled {
            return None;
        }
        let excess = self.consecutive_failures.checked_sub(AUTO_PAUSE_DEFAULT)?;
        let last = self.last_run?;
        let delay = (BACKOFF_BASE_SECS << excess.min(16)).min(BACKOFF_MAX_SECS);
        Some(last + CDuration::seconds(delay))
    }
    /// When the job is next eligible to run: its next fire time, pushed past any failure backoff.
    pub fn due_at(&self) -> Option<DateTime<Utc>> {
        let n = self.next_run()?;
        Some(match self.failure_backoff_until() {
            Some(b) if b > n => b,
            _ => n,
        })
    }
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.due_at().is_some_and(|t| t <= now)
    }
}

/// Partial update applied by [`CronStore::update_job`]. `Some(None)`-style clearing uses empty
/// strings / lists.
#[derive(Debug, Clone, Default)]
pub struct JobPatch {
    pub schedule: Option<String>,
    pub timezone: Option<String>,
    pub skip_dates: Option<Vec<String>>,
    pub auto_pause_after_failures: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub prompt: Option<String>,
}

/// One finished run, appended to `cron-history.jsonl` beside the job file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryRow {
    pub job_id: String,
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub ok: bool,
    #[serde(default)]
    pub timed_out: bool,
    pub output: String,
}

fn validate_skip_dates(d: &[String]) -> Result<Vec<String>> {
    d.iter()
        .map(|s| {
            chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                .map(|n| n.format("%Y-%m-%d").to_string())
                .map_err(|_| anyhow!("bad skip date '{s}' (use YYYY-MM-DD)"))
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct NewJob {
    pub schedule: String,
    pub agent: Option<String>,
    pub prompt: String,
    pub command: Option<String>,
    pub cwd: Option<PathBuf>,
    pub timezone: Option<String>,
    pub skip_dates: Vec<String>,
    pub auto_pause_after_failures: Option<u32>,
    pub timeout_secs: Option<u64>,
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
        if let Some(t) = &n.timezone {
            JobTz::parse(t)?;
        }
        let skip_dates = validate_skip_dates(&n.skip_dates)?;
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
            timezone: n.timezone.filter(|t| !t.trim().is_empty()),
            skip_dates,
            consecutive_failures: 0,
            auto_pause_after_failures: n.auto_pause_after_failures,
            auto_paused: false,
            timeout_secs: n.timeout_secs,
            last_error: None,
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
                if enabled {
                    // Resuming clears the failure streak so the job gets a fresh budget.
                    jobs[i].auto_paused = false;
                    jobs[i].consecutive_failures = 0;
                }
                Ok(true)
            }
            None => Ok(false),
        })
    }

    /// Apply a validated partial update by id or unique prefix.
    pub fn update_job(&self, id: &str, p: JobPatch) -> Result<Job> {
        if let Some(s) = &p.schedule {
            Schedule::parse(s)?;
        }
        if let Some(t) = &p.timezone {
            JobTz::parse(t)?;
        }
        let skip = p
            .skip_dates
            .as_deref()
            .map(validate_skip_dates)
            .transpose()?;
        self.update(|jobs| {
            let i = resolve_idx(jobs, id)?.ok_or_else(|| anyhow!("no such job '{id}'"))?;
            let j = &mut jobs[i];
            if let Some(s) = p.schedule {
                j.schedule = s.trim().to_string();
            }
            if let Some(t) = p.timezone {
                j.timezone = Some(t).filter(|t| !t.trim().is_empty());
            }
            if let Some(d) = skip {
                j.skip_dates = d;
            }
            if let Some(n) = p.auto_pause_after_failures {
                j.auto_pause_after_failures = Some(n);
            }
            if let Some(n) = p.timeout_secs {
                j.timeout_secs = Some(n);
            }
            if let Some(pr) = p.prompt {
                j.prompt = pr;
            }
            Ok(j.clone())
        })
    }

    pub fn history_path(&self) -> PathBuf {
        self.file.with_file_name("cron-history.jsonl")
    }

    /// Newest-last run history, optionally for one job (id or prefix), at most `limit` rows.
    pub fn history(&self, id: Option<&str>, limit: usize) -> Result<Vec<HistoryRow>> {
        let want = match id {
            Some(i) => Some(self.get(i)?.map(|j| j.id).unwrap_or_else(|| i.to_string())),
            None => None,
        };
        let mut rows: Vec<HistoryRow> = crate::store::read_jsonl(&self.history_path())?;
        if let Some(w) = want {
            rows.retain(|r| r.job_id == w);
        }
        let skip = rows.len().saturating_sub(limit);
        Ok(rows.split_off(skip))
    }

    fn append_history(&self, row: &HistoryRow) {
        let path = self.history_path();
        let res = (|| -> Result<()> {
            crate::store::append_line(&path, &serde_json::to_string(row)?)?;
            if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > HISTORY_PRUNE_BYTES {
                let _g = FileLock::acquire(&path)?;
                let rows: Vec<HistoryRow> = crate::store::read_jsonl(&path)?;
                let keep = &rows[rows.len().saturating_sub(HISTORY_KEEP_ROWS)..];
                let mut text = String::new();
                for r in keep {
                    text.push_str(&serde_json::to_string(r)?);
                    text.push('\n');
                }
                atomic_write(&path, text.as_bytes())?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            tracing::warn!("cron: failed to write history: {e:#}");
        }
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

    /// Settle jobs whose run was cut short (the scheduler stopped or crashed while they were
    /// `running`): clear the marker so the 2h busy guard does not block them, and re-arm a
    /// one-shot `at` job that `claim_due` had already disabled. Returns the ids touched.
    pub fn recover_interrupted(&self) -> Result<Vec<String>> {
        self.update(|jobs| {
            let mut out = vec![];
            for j in jobs.iter_mut() {
                if j.last_status.as_deref() != Some("running") {
                    continue;
                }
                j.last_status = Some("interrupted".into());
                j.last_error = Some("run interrupted by scheduler shutdown or crash".into());
                if matches!(j.parsed_schedule(), Ok(Schedule::At(_))) && !j.enabled {
                    j.enabled = true;
                    j.last_run = None;
                }
                out.push(j.id.clone());
            }
            Ok(out)
        })
    }

    /// Store the run outcome and apply the failure streak / auto-pause policy.
    fn record_outcome(
        &self,
        id: &str,
        ok: bool,
        status: String,
        error: Option<String>,
    ) -> Result<()> {
        self.update(|jobs| {
            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                j.last_status = Some(status);
                if ok {
                    j.consecutive_failures = 0;
                    j.last_error = None;
                } else {
                    j.consecutive_failures = j.consecutive_failures.saturating_add(1);
                    j.last_error = error;
                    let limit = j.auto_pause_limit();
                    if limit > 0 && j.consecutive_failures >= limit && j.enabled {
                        j.enabled = false;
                        j.auto_paused = true;
                    }
                }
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
        let started = Utc::now();
        let limit = job.timeout();
        let (res, timed_out) = match tokio::time::timeout(limit, run_job_body(job, runner)).await {
            Ok(r) => (r, false),
            Err(_) => (Err(anyhow!("timed out after {}s", limit.as_secs())), true),
        };
        let (ok, output) = match res {
            Ok(o) => (true, o),
            Err(e) => (false, format!("{e:#}")),
        };
        let output = crate::redact::redact(&output);
        let status = format!(
            "{}: {}",
            if ok { "ok" } else { "error" },
            clip(&output, MAX_STATUS)
        );
        if let Err(e) = self.record_outcome(
            &job.id,
            ok,
            status,
            (!ok).then(|| clip(&output, MAX_STATUS)),
        ) {
            tracing::warn!("cron: failed to record status for {}: {e:#}", job.id);
        }
        self.append_history(&HistoryRow {
            job_id: job.id.clone(),
            started,
            finished: Utc::now(),
            ok,
            timed_out,
            output: clip(&output, 4000),
        });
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
    // Anything still marked running belongs to a previous scheduler that is gone.
    match store.recover_interrupted() {
        Ok(ids) if !ids.is_empty() => tracing::warn!("cron: recovered interrupted jobs {ids:?}"),
        Ok(_) => {}
        Err(e) => tracing::warn!("cron: recover interrupted jobs: {e:#}"),
    }
    // Due jobs run in the background so a long job never blocks the heartbeat, other jobs or shutdown.
    let mut running = tokio::task::JoinSet::new();
    loop {
        if *stop.borrow() {
            break;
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
            r = stop.changed() => { if r.is_err() || *stop.borrow() { break; } }
        }
    }
    // In-flight jobs are dropped without recording an outcome; unmark them.
    running.shutdown().await;
    if let Err(e) = store.recover_interrupted() {
        tracing::warn!("cron: recover interrupted jobs: {e:#}");
    }
    Ok(())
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
            timezone: None,
            skip_dates: vec![],
            consecutive_failures: 0,
            auto_pause_after_failures: None,
            auto_paused: false,
            timeout_secs: None,
            last_error: None,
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

    #[test]
    fn interrupted_runs_are_recovered_not_blocked_for_two_hours() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let rec = s
            .add(NewJob {
                schedule: "*/5 * * * *".into(),
                prompt: "r".into(),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        let once = s
            .add(NewJob {
                schedule: "at 2000-01-01T00:00:00Z".into(),
                prompt: "o".into(),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        let now = Utc::now() + CDuration::days(1);
        assert_eq!(s.claim_due(now).unwrap().len(), 2);
        // Crash here: both are stuck `running`, the one-shot disabled.
        assert!(s
            .claim_due(now + CDuration::minutes(10))
            .unwrap()
            .is_empty());
        let mut ids = s.recover_interrupted().unwrap();
        ids.sort();
        assert_eq!(ids.len(), 2);
        let r = s.get(&rec.id).unwrap().unwrap();
        assert_eq!(r.last_status.as_deref(), Some("interrupted"));
        assert_eq!(s.claim_due(now + CDuration::minutes(10)).unwrap().len(), 2);
        let o = s.get(&once.id).unwrap().unwrap();
        assert!(!o.enabled, "claimed again and disabled again");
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

    #[test]
    fn timezone_parse_and_cron_in_zone() {
        assert_eq!(JobTz::parse("").unwrap(), JobTz::Local);
        assert_eq!(JobTz::parse("UTC").unwrap(), JobTz::Utc);
        assert_eq!(
            JobTz::parse("+05:30").unwrap(),
            JobTz::Fixed(FixedOffset::east_opt(19800).unwrap())
        );
        assert_eq!(
            JobTz::parse("UTC-8").unwrap(),
            JobTz::Fixed(FixedOffset::west_opt(8 * 3600).unwrap())
        );
        assert!(JobTz::parse("Mars/Base").is_err());
        assert!(JobTz::parse("+99").is_err());
        // 09:00 in UTC-8 is 17:00 UTC.
        let s = Schedule::parse("0 9 * * *").unwrap();
        let tz = JobTz::parse("-08:00").unwrap();
        let n = s.next_after_in(t("2030-01-01T00:00:00Z"), tz).unwrap();
        assert_eq!(n, t("2030-01-01T17:00:00Z"));
        let n = s
            .next_after_in(t("2030-01-01T00:00:00Z"), JobTz::Utc)
            .unwrap();
        assert_eq!(n, t("2030-01-01T09:00:00Z"));
    }

    #[test]
    fn skip_dates_and_never_fires() {
        let mut j = job("0 12 * * *", "2030-01-01T00:00:00Z");
        j.timezone = Some("utc".into());
        j.skip_dates = vec!["2030-01-01".into(), "2030-01-02".into()];
        assert_eq!(j.next_run().unwrap(), t("2030-01-03T12:00:00Z"));
        assert!(Schedule::parse("0 0 31 2 *").unwrap().never_fires());
        assert!(!Schedule::parse("0 0 1 * *").unwrap().never_fires());
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        assert!(s
            .add(NewJob {
                schedule: "every 5m".into(),
                prompt: "x".into(),
                skip_dates: vec!["tomorrow".into()],
                ..Default::default()
            })
            .is_err());
        assert!(s
            .add(NewJob {
                schedule: "every 5m".into(),
                prompt: "x".into(),
                timezone: Some("Mars".into()),
                ..Default::default()
            })
            .is_err());
    }

    #[test]
    fn failure_backoff_for_never_pause_jobs() {
        let mut j = job("every 1m", "2030-01-01T00:00:00Z");
        j.auto_pause_after_failures = Some(0);
        j.last_run = Some(t("2030-01-01T01:00:00Z"));
        j.consecutive_failures = 4;
        assert!(j.failure_backoff_until().is_none());
        j.consecutive_failures = 5;
        assert_eq!(
            j.failure_backoff_until().unwrap(),
            t("2030-01-01T01:05:00Z")
        );
        j.consecutive_failures = 6;
        assert_eq!(
            j.failure_backoff_until().unwrap(),
            t("2030-01-01T01:10:00Z")
        );
        j.consecutive_failures = 40;
        assert_eq!(
            j.failure_backoff_until().unwrap(),
            t("2030-01-01T02:00:00Z")
        );
        // Backed off: not due on schedule, due after the backoff.
        j.consecutive_failures = 5;
        assert!(!j.is_due(t("2030-01-01T01:02:00Z")));
        assert!(j.is_due(t("2030-01-01T01:05:00Z")));
    }

    #[tokio::test]
    async fn auto_pause_after_repeated_failures_and_history() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "p".into(),
                cwd: Some(d.path().into()),
                auto_pause_after_failures: Some(2),
                ..Default::default()
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> =
            FakeRunner::new(vec![Err("boom"), Err("boom2"), Ok("fine")]);
        assert!(!s.run_now(&j.id, &runner).await.unwrap().ok);
        let a = s.get(&j.id).unwrap().unwrap();
        assert!(a.enabled);
        assert_eq!(a.consecutive_failures, 1);
        assert!(!s.run_now(&j.id, &runner).await.unwrap().ok);
        let a = s.get(&j.id).unwrap().unwrap();
        assert!(!a.enabled && a.auto_paused);
        assert_eq!(a.last_error.as_deref(), Some("boom2"));
        // Resuming resets the streak; a success keeps it at zero.
        assert!(s.set_enabled(&j.id, true).unwrap());
        let a = s.get(&j.id).unwrap().unwrap();
        assert!(a.enabled && !a.auto_paused && a.consecutive_failures == 0);
        assert!(s.run_now(&j.id, &runner).await.unwrap().ok);
        let h = s.history(Some(&j.id), 10).unwrap();
        assert_eq!(h.len(), 3);
        assert!(!h[0].ok && !h[1].ok && h[2].ok);
        assert_eq!(s.history(None, 2).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn job_timeout_counts_as_failure() {
        struct Slow;
        #[async_trait]
        impl AgentRunner for Slow {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("late".into())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "p".into(),
                cwd: Some(d.path().into()),
                timeout_secs: Some(1),
                ..Default::default()
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> = Arc::new(Slow);
        let r = s.run_now(&j.id, &runner).await.unwrap();
        assert!(!r.ok && r.output.contains("timed out"));
        assert!(s.history(Some(&j.id), 5).unwrap()[0].timed_out);
    }

    #[test]
    fn update_job_patches_and_validates() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "every 5m".into(),
                prompt: "x".into(),
                ..Default::default()
            })
            .unwrap();
        let u = s
            .update_job(
                &j.id,
                JobPatch {
                    timezone: Some("utc".into()),
                    skip_dates: Some(vec!["2031-02-03".into()]),
                    auto_pause_after_failures: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(u.timezone.as_deref(), Some("utc"));
        assert_eq!(u.skip_dates, vec!["2031-02-03".to_string()]);
        assert_eq!(u.auto_pause_limit(), 0);
        assert!(s
            .update_job(
                &j.id,
                JobPatch {
                    schedule: Some("nonsense".into()),
                    ..Default::default()
                }
            )
            .is_err());
    }
}
