//! Scheduler: jobs stored in `cron.json` (file-locked), schedules `every 30m` | `at <time>` | cron expr.
//!
//! The scheduler never talks to the engine directly; it only needs an [`AgentRunner`].
use crate::store::{atomic_write, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{
    DateTime, Duration as CDuration, FixedOffset, Local, LocalResult, NaiveDateTime, TimeZone, Utc,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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

    /// Like `run_in`, but also reports why the turn stopped. The default has no stop reason
    /// (runners that cannot tell are treated as a normal end of turn).
    async fn run_full(
        &self,
        agent: &str,
        prompt: &str,
        session: Option<String>,
        cwd: &std::path::Path,
    ) -> Result<TurnOutcome> {
        let text = self.run_in(agent, prompt, session, cwd).await?;
        Ok(TurnOutcome {
            text,
            stop_reason: None,
            tokens: None,
        })
    }

    /// Cancel the in-flight turn of `session`, if the runner can (heartbeat timeouts use it).
    fn cancel_session(&self, _session: &str) {}
}

/// Result of one unattended turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnOutcome {
    pub text: String,
    /// `None` / `end_turn` / `stop_sequence` / `tool_use` are normal; anything else (`max_tokens`,
    /// `refusal`, `cancelled`, `max_iterations`) means the turn ended abnormally.
    pub stop_reason: Option<String>,
    /// Input + output tokens the turn spent, when the runner can tell.
    pub tokens: Option<u64>,
}

impl TurnOutcome {
    /// The stop reason when the turn did not end normally: anything but `end_turn`,
    /// `stop_sequence` and `tool_use`, e.g. `max_tokens`, `max_iterations`, `max_cost` (the
    /// per-turn spend cap) or `refusal`.
    pub fn ended_abnormally(&self) -> Option<&str> {
        match self.stop_reason.as_deref() {
            None | Some("end_turn" | "stop_sequence" | "tool_use" | "") => None,
            Some(r) => Some(r),
        }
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

/// Shortest recurring interval a job may name.
pub const MIN_INTERVAL_SECS: i64 = 60;
/// Longest shell command a cron job may carry.
pub const MAX_COMMAND_CHARS: usize = 5000;

/// Refuse shell commands whose behaviour depends on expansion the scheduler cannot vet:
/// command substitution, parameter expansion, `$'..'`, brace expansion, positional or special
/// parameters, loops/case, any `$NAME` other than `$HOME`, and anything over 5000 chars.
/// Single-quoted text is literal, so `sed 's/x$/y/'` and `jq '{id, name}'` pass.
pub fn vet_command(cmd: &str) -> Result<()> {
    if cmd.chars().count() > MAX_COMMAND_CHARS {
        bail!("command is longer than {MAX_COMMAND_CHARS} characters");
    }
    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut word = String::new();
    let mut cmd_start = true;
    // End the current word: a loop/case keyword in command position is refused.
    fn end_word(word: &mut String, cmd_start: &mut bool) -> Result<()> {
        if !word.is_empty() {
            if *cmd_start && matches!(word.as_str(), "for" | "while" | "until" | "case" | "select")
            {
                bail!("`{word}` is not allowed in a scheduled command");
            }
            // `then`/`do`/`else` keep us in command position.
            *cmd_start = matches!(
                word.as_str(),
                "then" | "do" | "else" | "elif" | "if" | "!" | "{"
            );
            word.clear();
        }
        Ok(())
    }
    while i < n {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            word.push('x');
            i += 2;
            continue;
        }
        if c == '`' {
            bail!("command substitution (backticks) is not allowed in a scheduled command");
        }
        if c == '$' {
            match chars.get(i + 1).copied() {
                Some('(') => {
                    bail!("command substitution `$(..)` is not allowed in a scheduled command")
                }
                Some('{') => {
                    bail!("parameter expansion `${{..}}` is not allowed in a scheduled command")
                }
                Some('\'') if !in_double => {
                    bail!("`$'..'` quoting is not allowed in a scheduled command")
                }
                Some(d) if d.is_ascii_digit() || "@*#!?$-".contains(d) => {
                    bail!(
                        "positional/special parameter `${d}` is not allowed in a scheduled command"
                    )
                }
                Some(d) if d.is_ascii_alphabetic() || d == '_' => {
                    let mut j = i + 1;
                    let mut name = String::new();
                    while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                        name.push(chars[j]);
                        j += 1;
                    }
                    if name != "HOME" {
                        bail!(
                            "variable `${name}` is not allowed in a scheduled command (only $HOME)"
                        );
                    }
                    word.push('x');
                    i = j;
                    continue;
                }
                _ => {}
            }
            word.push('$');
            i += 1;
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                word.push('x');
            }
            '"' => {
                in_double = true;
                word.push('x');
            }
            '{' => {
                if let Some(rel) = chars[i + 1..].iter().position(|&x| x == '}') {
                    let body: String = chars[i + 1..i + 1 + rel].iter().collect();
                    if !body.is_empty()
                        && !body.contains(char::is_whitespace)
                        && (body.contains(',') || body.contains(".."))
                    {
                        bail!("brace expansion `{{{body}}}` is not allowed in a scheduled command");
                    }
                }
                word.push('{');
            }
            ' ' | '\t' => end_word(&mut word, &mut cmd_start)?,
            ';' | '\n' | '|' | '&' | '(' | ')' => {
                end_word(&mut word, &mut cmd_start)?;
                cmd_start = true;
            }
            _ => word.push(c),
        }
        i += 1;
    }
    if in_single || in_double {
        bail!("unterminated quote in command");
    }
    end_word(&mut word, &mut cmd_start)
}

/// Longest interval or offset a schedule may name (about 100 years); keeps every date
/// calculation far from chrono's overflow panics.
const MAX_SPAN_SECS: i64 = 100 * 366 * 86400;

pub(crate) fn parse_duration(s: &str) -> Result<CDuration> {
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
            let unit: i64 = match c {
                's' => 1,
                'm' => 60,
                'h' => 3600,
                'd' => 86400,
                'w' => 604800,
                _ => bail!("bad interval unit '{c}' in '{s}'"),
            };
            total = n
                .checked_mul(unit)
                .and_then(|v| total.checked_add(v))
                .filter(|t| *t <= MAX_SPAN_SECS)
                .ok_or_else(|| anyhow!("interval '{s}' is too large"))?;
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
    parse_time_in(s, JobTz::Local, Utc::now())
}

/// An absolute time (RFC 3339, or `YYYY-MM-DD HH:MM[:SS]` read in `tz`) or a natural phrase
/// resolved in `tz`: `9am`, `17:30`, `tomorrow 9am`, `today 15:00`, `in 90 mins`, `in 3 days`
/// (calendar days: the same wall time `n` days later).
pub fn parse_time_in(s: &str, tz: JobTz, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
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
            if let Some(t) = tz.resolve(&n) {
                return Ok(t);
            }
        }
    }
    if let Some(t) = parse_natural(s, tz, now) {
        return Ok(t);
    }
    bail!("cannot parse time '{s}' (use RFC3339, 'YYYY-MM-DD HH:MM', '9am', 'tomorrow 17:30' or 'in 90 mins')")
}

fn parse_natural(s: &str, tz: JobTz, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    use std::sync::OnceLock;
    static REL: OnceLock<regex::Regex> = OnceLock::new();
    static CLOCK: OnceLock<regex::Regex> = OnceLock::new();
    let low = s.trim().to_lowercase();
    let rel = REL.get_or_init(|| {
        regex::Regex::new(
            r"^in\s+(\d+)\s*(seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d|weeks?|w)$",
        )
        .unwrap()
    });
    if let Some(c) = rel.captures(&low) {
        let n: i64 = c[1].parse().ok()?;
        let unit = &c[2];
        let secs = match unit.chars().next()? {
            's' => Some(1),
            'm' => Some(60),
            'h' => Some(3600),
            _ => None,
        };
        if let Some(per) = secs {
            let total = n.checked_mul(per).filter(|t| *t <= MAX_SPAN_SECS)?;
            return now.checked_add_signed(CDuration::try_seconds(total)?);
        }
        let per_unit = if unit.starts_with('w') { 7 } else { 1 };
        let days = n
            .checked_mul(per_unit)
            .filter(|d| *d <= MAX_SPAN_SECS / 86400)?;
        let local = tz
            .naive_of(now)
            .checked_add_signed(CDuration::try_days(days)?)?;
        return tz.resolve(&local);
    }
    let clock = CLOCK.get_or_init(|| {
        regex::Regex::new(r"^(today|tomorrow)?\s*(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)?$")
            .unwrap()
    });
    let c = clock.captures(&low)?;
    let (mut h, m): (u32, u32) = (
        c[2].parse().ok()?,
        c.get(3).map_or(Ok(0), |m| m.as_str().parse()).ok()?,
    );
    let mer = c.get(4).map(|m| m.as_str());
    // A bare number is not a time.
    if mer.is_none() && c.get(3).is_none() {
        return None;
    }
    match mer {
        Some(_) if !(1..=12).contains(&h) => return None,
        Some("am") => h %= 12,
        Some(_) => h = h % 12 + 12,
        None if h > 23 => return None,
        None => {}
    }
    if m > 59 {
        return None;
    }
    let today = tz.naive_of(now).date();
    let at = |d: chrono::NaiveDate| tz.resolve(&d.and_hms_opt(h, m, 0)?);
    match c.get(1).map(|d| d.as_str()) {
        Some("tomorrow") => at(today.succ_opt()?),
        Some(_) => at(today).filter(|t| *t > now),
        None => at(today)
            .filter(|t| *t > now)
            .or_else(|| at(today.succ_opt()?)),
    }
}

fn normalize_cron(expr: &str) -> String {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() == 5 {
        format!("0 {}", parts.join(" "))
    } else {
        parts.join(" ")
    }
}

/// Store a one-shot's resolved instant (`at <RFC 3339>`) so a phrase like `at 9am` or
/// `in 2h` is evaluated once, at creation, in the job's zone. Other schedules are kept verbatim.
pub fn canonical_schedule(raw: &str, tz: JobTz) -> Result<String> {
    let t = raw.trim();
    match Schedule::parse_in(t, tz)? {
        Schedule::At(when) => {
            let body = t
                .strip_prefix("at ")
                .or_else(|| t.strip_prefix("At "))
                .unwrap_or(t);
            if DateTime::parse_from_rfc3339(body.trim()).is_ok() {
                Ok(t.to_string())
            } else {
                Ok(format!(
                    "at {}",
                    when.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                ))
            }
        }
        _ => Ok(t.to_string()),
    }
}

impl Schedule {
    pub fn parse(s: &str) -> Result<Self> {
        Self::parse_in(s, JobTz::Local)
    }

    /// Parse with one-shot times and phrases read in `tz`.
    pub fn parse_in(s: &str, tz: JobTz) -> Result<Self> {
        let t = s.trim();
        let low = t.to_lowercase();
        if low.starts_with("in ") || low.starts_with("tomorrow") || low.starts_with("today") {
            return Ok(Schedule::At(parse_time_in(t, tz, Utc::now())?));
        }
        if let Some(rest) = low
            .strip_prefix("every ")
            .or_else(|| low.strip_prefix("every"))
        {
            let d = parse_duration(rest)?;
            if d.num_seconds() < MIN_INTERVAL_SECS {
                bail!(
                    "interval schedules must be at least {MIN_INTERVAL_SECS}s (got '{}')",
                    rest.trim()
                );
            }
            return Ok(Schedule::Every(d));
        }
        if low.starts_with("at ") {
            return Ok(Schedule::At(parse_time_in(&t[3..], tz, Utc::now())?));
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
                    JobTz::Named(z) => next_cron_named(&s, after, z),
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
    /// An IANA zone (`America/New_York`): cron steps on its wall clock across DST.
    Named(chrono_tz::Tz),
}

/// Next fire of `s` after `after` on the wall clock of `tz`. A wall time inside a spring-forward
/// gap does not exist and is skipped; a wall time in a fall-back repeat takes the first instant,
/// or the second when the first is not after `after`.
fn next_cron_named(
    s: &cron::Schedule,
    after: DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> Option<DateTime<Utc>> {
    let floating = Utc.from_utc_datetime(&after.with_timezone(&tz).naive_local());
    for cand in s.after(&floating).take(MAX_SKIP_SCAN) {
        match tz.from_local_datetime(&cand.naive_utc()) {
            LocalResult::Single(t) => {
                let t = t.with_timezone(&Utc);
                if t > after {
                    return Some(t);
                }
            }
            LocalResult::Ambiguous(a, b) => {
                for t in [a, b] {
                    let t = t.with_timezone(&Utc);
                    if t > after {
                        return Some(t);
                    }
                }
            }
            LocalResult::None => {}
        }
    }
    None
}

impl JobTz {
    /// Wall-clock time of `t` in this zone.
    pub fn naive_of(&self, t: DateTime<Utc>) -> NaiveDateTime {
        match self {
            JobTz::Local => t.with_timezone(&Local).naive_local(),
            JobTz::Utc => t.naive_utc(),
            JobTz::Fixed(o) => t.with_timezone(o).naive_local(),
            JobTz::Named(z) => t.with_timezone(z).naive_local(),
        }
    }

    /// The instant a wall-clock time denotes in this zone. A repeated time takes its first
    /// instant; a time inside a spring-forward gap moves forward by the gap.
    pub fn resolve(&self, n: &NaiveDateTime) -> Option<DateTime<Utc>> {
        fn pick<T: TimeZone>(z: &T, n: &NaiveDateTime) -> Option<DateTime<Utc>> {
            match z.from_local_datetime(n) {
                LocalResult::Single(t) => Some(t.with_timezone(&Utc)),
                LocalResult::Ambiguous(a, _) => Some(a.with_timezone(&Utc)),
                LocalResult::None => match z.from_local_datetime(&(*n + CDuration::hours(1))) {
                    LocalResult::Single(t) => Some(t.with_timezone(&Utc)),
                    LocalResult::Ambiguous(a, _) => Some(a.with_timezone(&Utc)),
                    LocalResult::None => None,
                },
            }
        }
        match self {
            JobTz::Local => pick(&Local, n),
            JobTz::Utc => Some(Utc.from_utc_datetime(n)),
            JobTz::Fixed(o) => pick(o, n),
            JobTz::Named(z) => pick(z, n),
        }
    }

    /// `2026-03-08 09:00 EDT` style rendering of `t` in this zone.
    pub fn format(&self, t: DateTime<Utc>) -> String {
        match self {
            JobTz::Named(z) => t.with_timezone(z).format("%Y-%m-%d %H:%M %Z").to_string(),
            JobTz::Utc => t.format("%Y-%m-%d %H:%M UTC").to_string(),
            JobTz::Fixed(o) => t.with_timezone(o).format("%Y-%m-%d %H:%M %:z").to_string(),
            JobTz::Local => t
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M %:z")
                .to_string(),
        }
    }

    /// Accepts `local` (or empty), `utc`/`z`/`gmt`, `+05:30`, `-0800`, `+2`, `UTC+2`, `GMT-3`.
    /// IANA names (`America/New_York`, `Europe/London`) are accepted case-insensitively.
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
            _ => {
                return chrono_tz::TZ_VARIANTS
                    .iter()
                    .find(|z| z.name().eq_ignore_ascii_case(t))
                    .map(|z| JobTz::Named(*z))
                    .ok_or_else(|| {
                        anyhow!("unknown timezone '{t}' (use local, utc, an offset like +05:30 or an IANA name like America/New_York)")
                    })
            }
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
            JobTz::Named(z) => t.with_timezone(z).format("%Y-%m-%d").to_string(),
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
    /// Human label shown in lists, notifications and chat captions.
    #[serde(default)]
    pub name: Option<String>,
    /// Caption line placed above every delivered result.
    #[serde(default)]
    pub header: Option<String>,
    /// Reminder: no agent turn; the prompt text itself is delivered. A failed delivery records a
    /// failed run so a one-shot retries.
    #[serde(default)]
    pub notify_only: bool,
    /// Fire exactly on the slot; without it hourly/daily jobs get a deterministic jitter.
    #[serde(default)]
    pub strict_schedule: bool,
    /// Reuse one session (`cron-<id>`) across runs; false = a fresh chat per run.
    #[serde(default = "yes")]
    pub persistent_session: bool,
    /// Delivery route (see `delivery::Route`); None = the default (inbox).
    #[serde(default)]
    pub deliver: Option<String>,
    /// Suppress the completion post (failures still alert).
    #[serde(default)]
    pub silent: bool,
    /// Keep results out of chat targets (inbox only).
    #[serde(default)]
    pub hide_in_chat: bool,
    /// `ask` | `auto` | `readonly`, pinned for this job's turns.
    #[serde(default)]
    pub approval_mode: Option<String>,
    /// Cheap pre-check (`irq` probe spec) consulted before spending a model turn.
    #[serde(default)]
    pub probe: Option<String>,
    /// Slots before this instant were deliberately skipped (missed by more than the catch-up
    /// window, e.g. while the scheduler was down).
    #[serde(default)]
    pub resume_from: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_posted_hash: Option<String>,
    /// Consecutive runs that produced the same (normalised) result.
    #[serde(default)]
    pub dupes: u32,
    #[serde(default)]
    pub last_posted_at: Option<DateTime<Utc>>,
    /// An operator acknowledged the latest failure; repeat alerts stay quiet until a success.
    #[serde(default)]
    pub acked: bool,
    /// Dashboard cron folder this job is filed under (`cron_folders.json` id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
}

/// A minute missed by a tick by up to this long still fires once.
pub const CATCH_UP_SECS: i64 = 600;

pub const AUTO_PAUSE_DEFAULT: u32 = 5;
pub const DEFAULT_TIMEOUT_SECS: u64 = 1800;
const BACKOFF_BASE_SECS: i64 = 300;
const BACKOFF_MAX_SECS: i64 = 3600;
const HISTORY_PRUNE_BYTES: u64 = 2_000_000;
const MAX_SKIP_SCAN: usize = 5000;

fn default_agent() -> String {
    "dev-team".into()
}
fn yes() -> bool {
    true
}

impl Job {
    pub fn parsed_schedule(&self) -> Result<Schedule> {
        Schedule::parse_in(&self.schedule, self.tz())
    }
    /// Next fire rendered in the job's own zone (`-` when none).
    pub fn next_in_zone(&self) -> String {
        self.next_run()
            .map(|t| self.tz().format(t))
            .unwrap_or_else(|| "-".into())
    }
    pub fn tz(&self) -> JobTz {
        self.timezone
            .as_deref()
            .and_then(|t| JobTz::parse(t).ok())
            .unwrap_or(JobTz::Local)
    }
    /// Label for lists and notifications: the name, else the id.
    pub fn label(&self) -> String {
        match self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(n) => format!("{n} ({})", self.id),
            None => self.id.clone(),
        }
    }
    /// Deterministic spread (derived from the id) that keeps every job on the same minute from
    /// firing together: none for sub-hourly schedules, 0-5 min for hourly-ish, 0-59 min for daily
    /// or longer. Strict jobs, one-shots and `every` schedules (which would drift) get none.
    pub fn jitter_secs(&self) -> i64 {
        if self.strict_schedule {
            return 0;
        }
        let Ok(Schedule::Cron(e)) = self.parsed_schedule() else {
            return 0;
        };
        let Ok(s) = cron::Schedule::from_str(&e) else {
            return 0;
        };
        let mut it = s.after(&self.created);
        let (Some(a), Some(b)) = (it.next(), it.next()) else {
            return 0;
        };
        let period = (b - a).num_seconds();
        let max = if period < 3600 {
            0
        } else if period < 86400 {
            300
        } else {
            3540
        };
        if max == 0 {
            return 0;
        }
        let h = Sha256::digest(self.id.as_bytes());
        let n = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as i64;
        n % (max + 1)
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
            _ => {
                let base = self.last_run.unwrap_or(self.created);
                s.next_after_in(base.max(self.resume_from.unwrap_or(base)), tz)
            }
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
        let n = self.next_run()? + CDuration::seconds(self.jitter_secs());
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
    /// Empty string clears (also for `header`, `deliver`, `approval_mode`, `probe`, `command`).
    pub name: Option<String>,
    pub header: Option<String>,
    pub notify_only: Option<bool>,
    pub strict_schedule: Option<bool>,
    pub persistent_session: Option<bool>,
    pub deliver: Option<String>,
    pub silent: Option<bool>,
    pub hide_in_chat: Option<bool>,
    pub approval_mode: Option<String>,
    pub probe: Option<String>,
    pub agent: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Cron folder id; empty string un-files the job.
    pub folder_id: Option<String>,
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
    /// Skipped because the probe found nothing to do.
    #[serde(default)]
    pub idle: bool,
}

/// Keep each job's newest `per_job` rows, then the newest `total` rows overall (order preserved).
fn trim_history(rows: Vec<HistoryRow>, per_job: usize, total: usize) -> Vec<HistoryRow> {
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    let mut keep: Vec<HistoryRow> = Vec::with_capacity(rows.len());
    for r in rows.into_iter().rev() {
        let n = seen.entry(r.job_id.clone()).or_insert(0);
        *n += 1;
        if *n <= per_job && keep.len() < total {
            keep.push(r);
        }
    }
    keep.reverse();
    keep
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
    pub name: Option<String>,
    pub header: Option<String>,
    pub notify_only: bool,
    pub strict_schedule: bool,
    /// None = persistent (the default).
    pub persistent_session: Option<bool>,
    pub deliver: Option<String>,
    pub silent: bool,
    pub hide_in_chat: bool,
    pub approval_mode: Option<String>,
    pub probe: Option<String>,
}

fn none_if_blank(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn check_route(r: &Option<String>) -> Result<()> {
    if let Some(r) = r.as_deref().filter(|r| !r.trim().is_empty()) {
        crate::delivery::Route::parse(r)?;
    }
    Ok(())
}

fn check_approval(a: &Option<String>) -> Result<()> {
    match a.as_deref().map(str::trim) {
        None | Some("" | "ask" | "auto" | "readonly") => Ok(()),
        Some(o) => bail!("bad approval mode '{o}' (ask|auto|readonly)"),
    }
}

/// What kind of message a delivery is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryKind {
    Result,
    Failure,
    Reminder,
}

/// Where a job's results and alerts go. Absent on a bare store (tests, embedded use).
#[async_trait]
pub trait CronSink: Send + Sync {
    async fn deliver(&self, job: &Job, kind: DeliveryKind, title: &str, body: &str) -> Result<()>;
}

/// Verdict of a job's cheap pre-check (`Job::probe`), consulted before spending a model turn.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeVerdict {
    /// Nothing to do: skip the turn (the reason is logged in the history).
    Quiet(String),
    /// Run the turn; the text is appended to the job's prompt.
    Wake(String),
    /// The watched subject ended: run once with the text, then disable the job.
    Terminal(String),
    /// No verdict: run on the job's own schedule.
    Fallback,
}

pub type ProbeFn = Arc<dyn Fn(&Job) -> ProbeVerdict + Send + Sync>;

#[derive(Clone)]
struct ProbeHandle(ProbeFn);
impl std::fmt::Debug for ProbeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeFn")
    }
}

#[derive(Clone)]
struct SinkHandle(Arc<dyn CronSink>);
impl std::fmt::Debug for SinkHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CronSink")
    }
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
    sink: Option<SinkHandle>,
    probe: Option<ProbeHandle>,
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
        Self {
            file: file.into(),
            sink: None,
            probe: None,
        }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::cron_file())
    }
    /// Evaluate `Job::probe` specs with `f` (blocking; run off the async executor).
    pub fn with_probe(mut self, f: ProbeFn) -> Self {
        self.probe = Some(ProbeHandle(f));
        self
    }
    /// Deliver results and failure alerts through `sink`.
    pub fn with_sink(mut self, sink: Arc<dyn CronSink>) -> Self {
        self.sink = Some(SinkHandle(sink));
        self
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

    /// Add a job; every add (CLI, dashboard, agent tool) leaves a payload-free SEL row.
    pub fn add(&self, n: NewJob) -> Result<Job> {
        let kind = if n.command.is_some() {
            "command"
        } else {
            "prompt"
        };
        let r = self.add_inner(n);
        match &r {
            Ok(j) => crate::store::sel::emit_tool(
                "cron_add",
                "",
                "completed",
                &format!("{} ({kind})", j.id),
                None,
            ),
            Err(e) => {
                crate::store::sel::emit_tool("cron_add", "", "failed", kind, Some(&e.to_string()))
            }
        }
        r
    }

    fn add_inner(&self, n: NewJob) -> Result<Job> {
        let tz = match n.timezone.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(t) => JobTz::parse(t)?,
            None => JobTz::Local,
        };
        let schedule = canonical_schedule(&n.schedule, tz)?;
        let skip_dates = validate_skip_dates(&n.skip_dates)?;
        if n.command.is_none() && n.prompt.trim().is_empty() {
            bail!("job needs a prompt or a command");
        }
        if n.notify_only && n.prompt.trim().is_empty() {
            bail!("a notify-only job needs the message text as its prompt");
        }
        check_route(&n.deliver)?;
        check_approval(&n.approval_mode)?;
        if let Some(c) = &n.command {
            vet_command(c).map_err(|e| anyhow!("refused command: {e}"))?;
        }
        if let Err(e) = crate::governance::effective().permits_cron(n.command.as_deref()) {
            bail!("governance: {e}");
        }
        let cwd = match n.cwd {
            Some(c) => c,
            None => std::env::current_dir()?,
        };
        let job = Job {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            schedule,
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
            name: none_if_blank(n.name),
            header: none_if_blank(n.header),
            notify_only: n.notify_only,
            strict_schedule: n.strict_schedule,
            persistent_session: n.persistent_session.unwrap_or(true),
            deliver: none_if_blank(n.deliver),
            silent: n.silent,
            hide_in_chat: n.hide_in_chat,
            approval_mode: none_if_blank(n.approval_mode),
            probe: none_if_blank(n.probe),
            resume_from: None,
            last_posted_hash: None,
            dupes: 0,
            last_posted_at: None,
            acked: false,
            folder_id: None,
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
        let r = self.update(|jobs| match resolve_idx(jobs, id)? {
            Some(i) => {
                jobs.remove(i);
                Ok(true)
            }
            None => Ok(false),
        });
        match &r {
            Ok(true) => crate::store::sel::emit_tool("cron_remove", "", "completed", id, None),
            Ok(false) => {}
            Err(e) => {
                crate::store::sel::emit_tool("cron_remove", "", "failed", id, Some(&e.to_string()))
            }
        }
        r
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
        if let Some(t) = &p.timezone {
            JobTz::parse(t)?;
        }
        let skip = p
            .skip_dates
            .as_deref()
            .map(validate_skip_dates)
            .transpose()?;
        check_route(&p.deliver)?;
        check_approval(&p.approval_mode)?;
        if let Some(c) = p.command.as_deref().filter(|c| !c.trim().is_empty()) {
            vet_command(c).map_err(|e| anyhow!("refused command: {e}"))?;
        }
        self.update(|jobs| {
            let i = resolve_idx(jobs, id)?.ok_or_else(|| anyhow!("no such job '{id}'"))?;
            let j = &mut jobs[i];
            if let Some(t) = p.timezone {
                j.timezone = Some(t).filter(|t| !t.trim().is_empty());
            }
            if let Some(s) = p.schedule {
                j.schedule = canonical_schedule(&s, j.tz())?;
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
            if let Some(v) = p.name {
                j.name = none_if_blank(Some(v));
            }
            if let Some(v) = p.header {
                j.header = none_if_blank(Some(v));
            }
            if let Some(v) = p.deliver {
                j.deliver = none_if_blank(Some(v));
            }
            if let Some(v) = p.approval_mode {
                j.approval_mode = none_if_blank(Some(v));
            }
            if let Some(v) = p.probe {
                j.probe = none_if_blank(Some(v));
            }
            if let Some(v) = p.agent.and_then(|v| none_if_blank(Some(v))) {
                j.agent = v;
            }
            if let Some(v) = p.command {
                j.command = none_if_blank(Some(v));
            }
            if let Some(v) = p.cwd {
                j.cwd = v;
            }
            if let Some(v) = p.folder_id {
                j.folder_id = none_if_blank(Some(v));
            }
            if let Some(v) = p.notify_only {
                j.notify_only = v;
            }
            if let Some(v) = p.strict_schedule {
                j.strict_schedule = v;
            }
            if let Some(v) = p.persistent_session {
                j.persistent_session = v;
            }
            if let Some(v) = p.silent {
                j.silent = v;
            }
            if let Some(v) = p.hide_in_chat {
                j.hide_in_chat = v;
            }
            if j.notify_only && j.prompt.trim().is_empty() {
                bail!("a notify-only job needs the message text as its prompt");
            }
            if j.command.is_none() && j.prompt.trim().is_empty() {
                bail!("job needs a prompt or a command");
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
            let (per_job, total) = crate::config::Config::load()
                .map(|c| {
                    (
                        c.cron_history.max_records_per_job,
                        c.cron_history.max_index_records,
                    )
                })
                .unwrap_or((100, 1000));
            let per_job = per_job.max(1) as usize;
            let total = total.max(1) as usize;
            let big = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > HISTORY_PRUNE_BYTES;
            // Cheap check first: only rewrite when this job is over its cap or the file is big.
            let _g = FileLock::acquire(&path)?;
            let rows: Vec<HistoryRow> = crate::store::read_jsonl(&path)?;
            let mine = rows.iter().filter(|r| r.job_id == row.job_id).count();
            if mine > per_job || rows.len() > total || big {
                let kept = trim_history(rows, per_job, total);
                let mut text = String::new();
                for r in &kept {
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
                    // A cron slot missed by more than the catch-up window (scheduler down, long
                    // run) is skipped, not replayed: resume from now.
                    let late = j.due_at().map(|d| (now - d).num_seconds()).unwrap_or(0);
                    if late > CATCH_UP_SECS && matches!(j.parsed_schedule(), Ok(Schedule::Cron(_)))
                    {
                        j.resume_from = Some(now);
                        continue;
                    }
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
                    j.acked = false;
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
        let mut job = job.clone();
        let mut terminal = false;
        if let (Some(_), Some(pf)) = (job.probe.as_ref(), self.probe.as_ref()) {
            let (pf, j) = (pf.0.clone(), job.clone());
            let v = tokio::task::spawn_blocking(move || pf(&j))
                .await
                .unwrap_or(ProbeVerdict::Fallback);
            match v {
                ProbeVerdict::Quiet(why) => return self.finish_skipped(&job, started, &why),
                ProbeVerdict::Wake(b) => job.prompt = format!("{}\n\n{b}", job.prompt),
                ProbeVerdict::Terminal(b) => {
                    terminal = true;
                    job.prompt = format!("{}\n\n{b}", job.prompt);
                }
                ProbeVerdict::Fallback => {}
            }
        }
        let limit = job.timeout();
        let (res, timed_out) = if job.notify_only {
            (Ok(job.prompt.clone()), false)
        } else {
            let body = crate::governance::with_approval(
                job.approval_mode.as_deref(),
                run_job_body(&job, runner),
            );
            match tokio::time::timeout(limit, body).await {
                Ok(r) => (r, false),
                Err(_) => (Err(anyhow!("timed out after {}s", limit.as_secs())), true),
            }
        };
        let (mut ok, mut output) = match res {
            Ok(o) => (true, o),
            Err(e) => (false, format!("{e:#}")),
        };
        output = crate::redact::redact(&output);
        // A reminder is only done once it has actually been delivered.
        if ok && job.notify_only {
            if let Err(e) = self.deliver(&job, DeliveryKind::Reminder, &output).await {
                ok = false;
                output = format!("delivery failed: {e:#}");
            }
        }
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
        if ok && !job.notify_only {
            self.post_result(&job, &output).await;
        } else if !ok {
            self.post_failure(&job, &output).await;
            if job.notify_only {
                self.rearm_one_shot(&job.id);
            }
        }
        if terminal {
            let _ = self.set_enabled(&job.id, false);
        }
        self.append_history(&HistoryRow {
            job_id: job.id.clone(),
            started,
            finished: Utc::now(),
            ok,
            timed_out,
            output: clip(&output, 4000),
            idle: false,
        });
        RunRecord {
            job_id: job.id.clone(),
            ok,
            output,
        }
    }

    fn finish_skipped(&self, job: &Job, started: DateTime<Utc>, why: &str) -> RunRecord {
        let output = format!("skipped: probe quiet ({why})");
        if let Err(e) = self.record_outcome(&job.id, true, output.clone(), None) {
            tracing::warn!("cron: failed to record status for {}: {e:#}", job.id);
        }
        self.append_history(&HistoryRow {
            job_id: job.id.clone(),
            started,
            finished: Utc::now(),
            ok: true,
            timed_out: false,
            output: clip(&output, 4000),
            idle: true,
        });
        RunRecord {
            job_id: job.id.clone(),
            ok: true,
            output,
        }
    }

    async fn deliver(&self, job: &Job, kind: DeliveryKind, body: &str) -> Result<()> {
        match &self.sink {
            Some(s) => s.0.deliver(job, kind, &job.label(), body).await,
            None => Ok(()),
        }
    }

    /// Post a successful result: header caption, duplicate suppression, `silent` honoured.
    async fn post_result(&self, job: &Job, output: &str) {
        if self.sink.is_none() || job.silent || output.trim().is_empty() {
            return;
        }
        let hash = crate::delivery::dedup_hash(output);
        let (verdict, (h, n, at)) = crate::delivery::dedup_step(
            job.last_posted_hash.as_deref(),
            job.dupes,
            job.last_posted_at,
            &hash,
            Utc::now(),
        );
        let caption = match verdict {
            crate::delivery::Dedup::Suppress => None,
            crate::delivery::Dedup::Post => Some(String::new()),
            crate::delivery::Dedup::Repost { times } => {
                Some(format!("(same result {times} times in a row)\n"))
            }
        };
        let id = job.id.clone();
        let commit = |store: &Self| {
            let _ = store.update(|jobs| {
                if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                    j.last_posted_hash = Some(h.clone());
                    j.dupes = n;
                    j.last_posted_at = at;
                }
                Ok(())
            });
        };
        let Some(caption) = caption else {
            // Suppressed duplicate: nothing to deliver, just count it.
            commit(self);
            return;
        };
        let head = job
            .header
            .as_deref()
            .map(|h| format!("{h}\n"))
            .unwrap_or_default();
        match self
            .deliver(
                job,
                DeliveryKind::Result,
                &format!("{head}{caption}{output}"),
            )
            .await
        {
            // Dedup state only advances once the result actually went out, so a failed delivery
            // is retried by the next identical run instead of being suppressed.
            Ok(()) => commit(self),
            Err(e) => tracing::warn!("cron: delivery for {} failed: {e:#}", job.id),
        }
    }

    /// Alert on a failed run (unless an operator acknowledged the streak).
    async fn post_failure(&self, job: &Job, error: &str) {
        if self.sink.is_none() {
            return;
        }
        let cur = self
            .get(&job.id)
            .ok()
            .flatten()
            .unwrap_or_else(|| job.clone());
        if job.acked {
            return;
        }
        let mut body = format!(
            "cron job {} failed ({} in a row): {}",
            cur.label(),
            cur.consecutive_failures,
            clip(error, 600)
        );
        if cur.auto_paused {
            body.push_str(
                "\nThe job was paused after repeated failures; resume it with `cron enable`.",
            );
        }
        if let Err(e) = self.deliver(&cur, DeliveryKind::Failure, &body).await {
            tracing::warn!("cron: failure alert for {} failed: {e:#}", job.id);
        }
    }

    /// A one-shot reminder that failed to deliver goes back to pending so the next tick retries.
    fn rearm_one_shot(&self, id: &str) {
        let _ = self.update(|jobs| {
            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                if matches!(j.parsed_schedule(), Ok(Schedule::At(_))) && !j.auto_paused {
                    j.enabled = true;
                    j.last_run = None;
                }
            }
            Ok(())
        });
    }

    /// Un-file every job in `folder_id` (the folder was deleted); returns how many changed.
    pub fn clear_folder(&self, folder_id: &str) -> Result<usize> {
        self.update(|jobs| {
            let mut n = 0;
            for j in jobs.iter_mut() {
                if j.folder_id.as_deref() == Some(folder_id) {
                    j.folder_id = None;
                    n += 1;
                }
            }
            Ok(n)
        })
    }

    /// Acknowledge (or un-acknowledge) a job's latest failure.
    pub fn set_acked(&self, id: &str, acked: bool) -> Result<bool> {
        self.update(|jobs| match resolve_idx(jobs, id)? {
            Some(i) => {
                jobs[i].acked = acked;
                Ok(true)
            }
            None => Ok(false),
        })
    }
}

async fn run_job_body(job: &Job, runner: &Arc<dyn AgentRunner>) -> Result<String> {
    if let Some(cmd) = &job.command {
        vet_command(cmd).map_err(|e| anyhow!("refused command: {e}"))?;
        let sb = crate::tools::gate::Gate::new(crate::tools::gate::Mode::Auto, &job.cwd)
            .sandboxing()
            .map_err(|e| anyhow!("{e}"))?;
        let mut c =
            crate::sandbox::scoped(sb, async { crate::sandbox::shell_command("sh", cmd) }).await;
        let out = c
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
    // One session per job keeps a recurring job's context; `new_chat_per_run` starts fresh.
    let session = if job.persistent_session {
        format!("cron-{}", job.id)
    } else {
        format!("cron-{}-{}", job.id, Utc::now().format("%Y%m%d%H%M%S"))
    };
    // A recurring job that keeps a ledger in its own session resumes from it.
    let prompt = if job.persistent_session {
        format!(
            "{}{}",
            crate::ledger_tools::wake_prefix(&crate::paths::sessions_dir(), &session),
            job.prompt
        )
    } else {
        job.prompt.clone()
    };
    crate::governance::with_surface(
        "cron",
        runner.run_in(&job.agent, &prompt, Some(session), &job.cwd),
    )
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
    #[test]
    fn huge_relative_times_and_intervals_error_instead_of_panicking() {
        for s in [
            "in 999999999999 days",
            "in 99999999999999 hours",
            "in 9223372036854775807 weeks",
            "in 99999999999999999999 mins",
            "every 99999999999999999d",
            "every 9223372036854775807s",
        ] {
            assert!(Schedule::parse(s).is_err(), "{s}");
            assert!(canonical_schedule(s, JobTz::Utc).is_err(), "{s}");
        }
        assert!(Schedule::parse("in 3 days").is_ok());
    }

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
            name: None,
            header: None,
            notify_only: false,
            strict_schedule: false,
            persistent_session: true,
            deliver: None,
            silent: false,
            hide_in_chat: false,
            approval_mode: None,
            probe: None,
            resume_from: None,
            last_posted_hash: None,
            dupes: 0,
            last_posted_at: None,
            acked: false,
            folder_id: None,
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
                schedule: "every 5m".into(),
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

    // ---- delivery, jitter, catch-up ------------------------------------------------------

    #[derive(Default)]
    struct RecSink {
        got: std::sync::Mutex<Vec<(DeliveryKind, String)>>,
        fail: bool,
        down: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl CronSink for RecSink {
        async fn deliver(&self, _j: &Job, k: DeliveryKind, _t: &str, b: &str) -> Result<()> {
            if self.fail || self.down.load(std::sync::atomic::Ordering::SeqCst) {
                bail!("transport down");
            }
            self.got.lock().unwrap().push((k, b.to_string()));
            Ok(())
        }
    }
    fn sinked(d: &tempfile::TempDir, sink: Arc<RecSink>) -> CronStore {
        CronStore::new(d.path().join("cron.json")).with_sink(sink)
    }

    #[test]
    fn jitter_is_deterministic_bounded_and_skipped_when_strict_or_frequent() {
        let mut hourly = job("0 * * * *", "2030-01-01T00:00:00Z");
        let mut daily = job("0 9 * * *", "2030-01-01T00:00:00Z");
        let frequent = job("*/5 * * * *", "2030-01-01T00:00:00Z");
        let every = job("every 2h", "2030-01-01T00:00:00Z");
        assert!((0..=300).contains(&hourly.jitter_secs()));
        assert!((0..=3540).contains(&daily.jitter_secs()));
        assert_eq!(hourly.jitter_secs(), hourly.jitter_secs());
        assert_eq!(frequent.jitter_secs(), 0);
        assert_eq!(every.jitter_secs(), 0);
        // Different ids spread out.
        let spread: std::collections::HashSet<i64> = (0..20)
            .map(|i| {
                daily.id = format!("job{i}");
                daily.jitter_secs()
            })
            .collect();
        assert!(spread.len() > 5);
        hourly.strict_schedule = true;
        assert_eq!(hourly.jitter_secs(), 0);
        // Jitter delays the due time.
        let mut j = job("0 9 * * *", "2030-01-01T00:00:00Z");
        j.timezone = Some("utc".into());
        let base = j.next_run().unwrap();
        assert_eq!(
            j.due_at().unwrap(),
            base + CDuration::seconds(j.jitter_secs())
        );
        j.strict_schedule = true;
        assert_eq!(j.due_at().unwrap(), base);
    }

    #[tokio::test]
    async fn late_tick_catches_up_once_but_long_gaps_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "*/10 * * * *".into(),
                prompt: "x".into(),
                timezone: Some("utc".into()),
                ..Default::default()
            })
            .unwrap();
        // Pretend the job was created long ago.
        s.update(|jobs| {
            jobs[0].created = t("2030-01-01T00:00:00Z");
            Ok(())
        })
        .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        // 4 minutes after the 00:10 slot: inside the window, fires once.
        assert_eq!(
            s.run_due(t("2030-01-01T00:14:00Z"), &runner)
                .await
                .unwrap()
                .len(),
            1
        );
        // The scheduler was down for hours: the missed slots are skipped, not replayed.
        assert!(s
            .run_due(t("2030-01-01T06:03:00Z"), &runner)
            .await
            .unwrap()
            .is_empty());
        let got = s.get(&j.id).unwrap().unwrap();
        assert_eq!(got.resume_from, Some(t("2030-01-01T06:03:00Z")));
        // The next slot after the restart fires normally.
        assert_eq!(
            s.run_due(t("2030-01-01T06:10:30Z"), &runner)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fake.calls().len(), 2);
    }

    #[tokio::test]
    async fn results_are_delivered_with_header_and_duplicates_suppressed() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(RecSink::default());
        let s = sinked(&d, sink.clone());
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "p".into(),
                header: Some("Daily report".into()),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![
            Ok("status ok at 2030-01-01T10:00:00Z"),
            Ok("status ok at 2030-01-01T10:05:00Z"),
            Ok("status CHANGED"),
        ]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        let mut now = Utc::now();
        for _ in 0..3 {
            now += CDuration::minutes(2);
            s.run_due(now, &runner).await.unwrap();
        }
        let got = sink.got.lock().unwrap().clone();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].1.starts_with("Daily report\n"));
        assert!(got[1].1.contains("CHANGED"));
        // After 24h the unchanged result is posted again with a caption.
        s.update(|jobs| {
            jobs[0].last_posted_at = Some(now - CDuration::hours(25));
            jobs[0].last_posted_hash = Some(crate::delivery::dedup_hash("same"));
            jobs[0].dupes = 3;
            Ok(())
        })
        .unwrap();
        let r2: Arc<dyn AgentRunner> = FakeRunner::new(vec![Ok("same")]);
        now += CDuration::minutes(2);
        s.run_due(now, &r2).await.unwrap();
        let got = sink.got.lock().unwrap().clone();
        assert!(
            got[2].1.contains("(same result 4 times in a row)"),
            "{got:?}"
        );
        assert!(s.get(&j.id).unwrap().unwrap().dupes == 4);
    }

    #[tokio::test]
    async fn failed_delivery_does_not_mark_the_result_as_posted() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(RecSink::default());
        let s = sinked(&d, sink.clone());
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "p".into(),
                ..Default::default()
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> = FakeRunner::new(vec![Ok("X"), Ok("X")]);
        let mut now = Utc::now();
        sink.down.store(true, std::sync::atomic::Ordering::SeqCst);
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        assert!(sink.got.lock().unwrap().is_empty());
        assert!(s.get(&j.id).unwrap().unwrap().last_posted_hash.is_none());
        sink.down.store(false, std::sync::atomic::Ordering::SeqCst);
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        assert_eq!(sink.got.lock().unwrap().len(), 1, "same result is retried");
    }

    #[tokio::test]
    async fn silent_jobs_skip_completion_but_alert_on_failure_until_acked() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(RecSink::default());
        let s = sinked(&d, sink.clone());
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "p".into(),
                silent: true,
                ..Default::default()
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> =
            FakeRunner::new(vec![Ok("fine"), Err("boom"), Err("boom2")]);
        let mut now = Utc::now();
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        assert!(sink.got.lock().unwrap().is_empty());
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        {
            let g = sink.got.lock().unwrap();
            assert_eq!(g.len(), 1);
            assert_eq!(g[0].0, DeliveryKind::Failure);
            assert!(g[0].1.contains("boom"));
        }
        assert!(s.set_acked(&j.id, true).unwrap());
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        assert_eq!(
            sink.got.lock().unwrap().len(),
            1,
            "acked failure stays quiet"
        );
    }

    #[tokio::test]
    async fn notify_only_skips_the_runner_and_retries_when_delivery_fails() {
        let d = tempfile::tempdir().unwrap();
        let ok_sink = Arc::new(RecSink::default());
        let s = sinked(&d, ok_sink.clone());
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        let when = (Utc::now() + CDuration::seconds(1)).to_rfc3339();
        let j = s
            .add(NewJob {
                schedule: format!("at {when}"),
                prompt: "stand-up in 5".into(),
                notify_only: true,
                ..Default::default()
            })
            .unwrap();
        let later = Utc::now() + CDuration::minutes(1);
        s.run_due(later, &runner).await.unwrap();
        assert!(fake.calls().is_empty());
        assert_eq!(
            ok_sink.got.lock().unwrap().clone(),
            vec![(DeliveryKind::Reminder, "stand-up in 5".to_string())]
        );
        assert!(
            !s.get(&j.id).unwrap().unwrap().enabled,
            "delivered one-shot is done"
        );

        // A failing transport records a failed run and re-arms the one-shot.
        let d2 = tempfile::tempdir().unwrap();
        let bad = Arc::new(RecSink {
            fail: true,
            ..Default::default()
        });
        let s2 = sinked(&d2, bad);
        let j2 = s2
            .add(NewJob {
                schedule: format!("at {when}"),
                prompt: "call mom".into(),
                notify_only: true,
                ..Default::default()
            })
            .unwrap();
        let rs = s2.run_due(later, &runner).await.unwrap();
        assert!(!rs[0].ok && rs[0].output.contains("delivery failed"));
        let again = s2.get(&j2.id).unwrap().unwrap();
        assert!(again.enabled && again.last_run.is_none());
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn sessions_persist_per_job_unless_new_chat_per_run() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let a = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "p".into(),
                ..Default::default()
            })
            .unwrap();
        let b = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "q".into(),
                persistent_session: Some(false),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        let mut now = Utc::now();
        for _ in 0..2 {
            now += CDuration::minutes(2);
            s.run_due(now, &runner).await.unwrap();
        }
        let calls = fake.calls();
        let of = |p: &str| -> Vec<String> {
            calls
                .iter()
                .filter(|c| c.1 == p)
                .map(|c| c.2.clone().unwrap())
                .collect()
        };
        assert_eq!(of("p"), vec![format!("cron-{}", a.id); 2]);
        assert!(of("q")
            .iter()
            .all(|x| x.starts_with(&format!("cron-{}-", b.id))));
    }

    #[tokio::test]
    async fn probe_quiet_skips_the_turn_and_terminal_disables() {
        let d = tempfile::tempdir().unwrap();
        let mode = Arc::new(std::sync::Mutex::new(ProbeVerdict::Quiet("idle".into())));
        let m2 = mode.clone();
        let s = CronStore::new(d.path().join("cron.json"))
            .with_probe(Arc::new(move |_| m2.lock().unwrap().clone()));
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "check".into(),
                probe: Some("work-ledger".into()),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        let mut now = Utc::now() + CDuration::minutes(2);
        let r = s.run_due(now, &runner).await.unwrap();
        assert!(r[0].ok && r[0].output.contains("probe quiet"));
        assert!(fake.calls().is_empty());
        *mode.lock().unwrap() = ProbeVerdict::Wake("open: item 1".into());
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        assert!(fake.calls()[0].1.ends_with("open: item 1"));
        *mode.lock().unwrap() = ProbeVerdict::Terminal("all done".into());
        now += CDuration::minutes(2);
        s.run_due(now, &runner).await.unwrap();
        assert!(!s.get(&j.id).unwrap().unwrap().enabled);
    }

    #[test]
    fn add_and_update_validate_new_fields() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let bad = |n: NewJob| s.add(n).is_err();
        assert!(bad(NewJob {
            schedule: "every 1m".into(),
            prompt: "x".into(),
            deliver: Some("garbage".into()),
            ..Default::default()
        }));
        assert!(bad(NewJob {
            schedule: "every 1m".into(),
            prompt: "x".into(),
            approval_mode: Some("yolo".into()),
            ..Default::default()
        }));
        assert!(bad(NewJob {
            schedule: "every 1m".into(),
            command: Some("true".into()),
            notify_only: true,
            ..Default::default()
        }));
        let j = s
            .add(NewJob {
                schedule: "every 1m".into(),
                prompt: "x".into(),
                name: Some("nightly".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(j.label(), format!("nightly ({})", j.id));
        let u = s
            .update_job(
                &j.id,
                JobPatch {
                    name: Some("".into()),
                    strict_schedule: Some(true),
                    persistent_session: Some(false),
                    approval_mode: Some("readonly".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(u.name.is_none() && u.strict_schedule && !u.persistent_session);
        assert_eq!(u.approval_mode.as_deref(), Some("readonly"));
    }

    // ---- named zones and natural one-shots -------------------------------------------------

    fn ny() -> JobTz {
        JobTz::parse("America/New_York").unwrap()
    }

    #[test]
    fn iana_names_parse_case_insensitively_and_unknown_names_fail() {
        assert!(matches!(
            JobTz::parse("america/new_york"),
            Ok(JobTz::Named(_))
        ));
        assert!(matches!(JobTz::parse("Europe/London"), Ok(JobTz::Named(_))));
        assert!(JobTz::parse("Mars/Base").is_err());
        assert_eq!(
            ny().format(t("2026-07-01T13:00:00Z")),
            "2026-07-01 09:00 EDT"
        );
        assert_eq!(
            ny().format(t("2026-01-01T14:00:00Z")),
            "2026-01-01 09:00 EST"
        );
    }

    #[test]
    fn cron_steps_wall_clock_across_spring_forward() {
        let daily9 = Schedule::parse("0 9 * * *").unwrap();
        // 09:00 stays 09:00 local: 14:00Z before the change, 13:00Z after.
        assert_eq!(
            daily9
                .next_after_in(t("2026-03-07T15:00:00Z"), ny())
                .unwrap(),
            t("2026-03-08T13:00:00Z")
        );
        assert_eq!(
            daily9
                .next_after_in(t("2026-03-06T15:00:00Z"), ny())
                .unwrap(),
            t("2026-03-07T14:00:00Z")
        );
        // 02:30 does not exist on 8 March: that day is skipped.
        let skipped = Schedule::parse("30 2 * * *").unwrap();
        assert_eq!(
            skipped
                .next_after_in(t("2026-03-07T12:00:00Z"), ny())
                .unwrap(),
            t("2026-03-09T06:30:00Z")
        );
    }

    #[test]
    fn cron_handles_the_repeated_hour_on_fall_back() {
        let s = Schedule::parse("30 1 * * *").unwrap();
        // First pass (EDT) fires.
        let first = s.next_after_in(t("2026-10-31T12:00:00Z"), ny()).unwrap();
        assert_eq!(first, t("2026-11-01T05:30:00Z"));
        // Having fired, the repeat is not a second run: next is the following day.
        assert_eq!(
            s.next_after_in(first, ny()).unwrap(),
            t("2026-11-02T06:30:00Z")
        );
        // Entering the repeated hour late (first 01:30 is not after now) takes the second instant.
        assert_eq!(
            s.next_after_in(t("2026-11-01T06:10:00Z"), ny()).unwrap(),
            t("2026-11-01T06:30:00Z")
        );
    }

    #[test]
    fn natural_one_shots_resolve_in_the_job_zone() {
        let now = t("2026-03-07T15:00:00Z"); // 10:00 EST
        let p = |s: &str| parse_time_in(s, ny(), now).unwrap();
        assert_eq!(p("9am"), t("2026-03-08T13:00:00Z")); // already past today: tomorrow, now EDT
        assert_eq!(p("11:30pm"), t("2026-03-08T04:30:00Z")); // later today, EST
        assert_eq!(p("tomorrow 17:30"), t("2026-03-08T21:30:00Z"));
        assert_eq!(p("today 3pm"), t("2026-03-07T20:00:00Z"));
        assert_eq!(p("in 90 mins"), t("2026-03-07T16:30:00Z"));
        assert_eq!(p("in 2h"), t("2026-03-07T17:00:00Z"));
        // Calendar days keep the wall time across the DST change (not +72h).
        assert_eq!(p("in 3 days"), t("2026-03-10T14:00:00Z"));
        assert_eq!(p("2026-06-01 08:00"), t("2026-06-01T12:00:00Z"));
        assert!(
            parse_time_in("today 9am", ny(), now).is_err(),
            "already passed"
        );
        assert!(parse_time_in("9", ny(), now).is_err());
        assert!(parse_time_in("sometime", ny(), now).is_err());
    }

    #[test]
    fn named_zone_jobs_store_resolved_one_shots_and_skip_dates_in_zone() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let j = s
            .add(NewJob {
                schedule: "in 2h".into(),
                prompt: "stretch".into(),
                timezone: Some("America/New_York".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(j.schedule.starts_with("at 20"), "{}", j.schedule);
        assert!(matches!(j.parsed_schedule(), Ok(Schedule::At(_))));
        let mut r = job("0 9 * * *", "2026-03-01T00:00:00Z");
        r.timezone = Some("America/New_York".into());
        r.skip_dates = vec!["2026-03-09".into()];
        r.last_run = Some(t("2026-03-08T13:00:00Z"));
        // 9 March (zone date) is skipped: next fire is 10 March 09:00 EDT.
        assert_eq!(r.next_run().unwrap(), t("2026-03-10T13:00:00Z"));
        assert_eq!(r.next_in_zone(), "2026-03-10 09:00 EDT");
        // Zone changes through update re-resolve nothing destructive.
        let u = s
            .update_job(
                &j.id,
                JobPatch {
                    schedule: Some("tomorrow 8am".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(u.schedule.starts_with("at 20"));
    }

    #[test]
    fn vet_command_refuses_expansion_and_allows_quoted_literals() {
        for bad in [
            "echo $(date)",
            "echo `date`",
            "echo $((1+2))",
            "echo ${X:-d}",
            "echo $'a\\nb'",
            "echo {a,b}",
            "echo {1..9}",
            "echo $1",
            "echo $@",
            "echo $*",
            "echo $#",
            "echo $!",
            "echo $?",
            "echo $$",
            "echo $-",
            "for i in 1 2; do echo hi; done",
            "true; while true; do x; done",
            "until false; do x; done",
            "case x in x) echo;; esac",
            "echo $SECRET_TOKEN",
            "echo \"$(date)\"",
        ] {
            assert!(vet_command(bad).is_err(), "{bad}");
        }
        assert!(vet_command(&"a".repeat(5001)).is_err());
        for ok in [
            "echo hi",
            "sed 's/x$/y/' f",
            "jq '{id, name}' f",
            "awk '{print $1}' f",
            "ls $HOME/x",
            "echo \"$HOME\" && echo done",
            "echo 'for $(x) `y`'",
            "echo format",
            "{ echo a; }",
            &"a".repeat(5000),
        ] {
            assert!(vet_command(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn add_update_and_fire_vet_commands() {
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        assert!(s
            .add(NewJob {
                schedule: "every 30m".into(),
                command: Some("echo $(date)".into()),
                ..Default::default()
            })
            .is_err());
        let j = s
            .add(NewJob {
                schedule: "every 30m".into(),
                command: Some("echo ok".into()),
                cwd: Some(d.path().into()),
                ..Default::default()
            })
            .unwrap();
        assert!(s
            .update_job(
                &j.id,
                JobPatch {
                    command: Some("echo `x`".into()),
                    ..Default::default()
                }
            )
            .is_err());
        // A job edited on disk behind our back is still refused when it fires.
        let mut bad = j.clone();
        bad.command = Some("echo $HOME; echo $SECRET".into());
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake;
        let r = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_job_body(&bad, &runner));
        assert!(r.unwrap_err().to_string().contains("refused command"));
    }

    #[test]
    fn intervals_under_a_minute_are_refused() {
        assert!(Schedule::parse("every 30s").is_err());
        assert!(Schedule::parse("every 59s").is_err());
        assert!(Schedule::parse("every 60s").is_ok());
        assert!(Schedule::parse("every 1m").is_ok());
        let d = tempfile::tempdir().unwrap();
        let s = CronStore::new(d.path().join("cron.json"));
        let e = s
            .add(NewJob {
                schedule: "every 30s".into(),
                prompt: "x".into(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(e.to_string().contains("at least 60s"), "{e}");
    }

    #[test]
    fn history_is_trimmed_per_job() {
        let row = |id: &str, n: i64| HistoryRow {
            job_id: id.into(),
            started: t("2026-03-01T00:00:00Z") + CDuration::minutes(n),
            finished: t("2026-03-01T00:00:00Z") + CDuration::minutes(n),
            ok: true,
            timed_out: false,
            output: n.to_string(),
            idle: false,
        };
        let mut rows = vec![];
        for n in 0..10 {
            rows.push(row("chatty", n));
        }
        rows.push(row("quiet", 11));
        let kept = trim_history(rows, 3, 100);
        assert_eq!(kept.iter().filter(|r| r.job_id == "chatty").count(), 3);
        assert_eq!(kept.iter().filter(|r| r.job_id == "quiet").count(), 1);
        assert_eq!(kept[0].output, "7");
        let kept = trim_history(kept, 3, 2);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1].job_id, "quiet");
    }
}
