//! The fleet probe: one deterministic call per patrol cycle that says whether anything in the fleet
//! needs the conductor's judgement. Output is metadata only (never transcript text).
//!
//! Inputs: a `probe-config.json` beside the spec naming the watched worker sessions, and the
//! session transcripts under the dev-team sessions dir (the path is derived, never configurable, so
//! an agent-authored config cannot steer the read elsewhere). A handled-set state file
//! (`<config>.state.json`) remembers what the conductor already acted on so a quiet cycle stays quiet.
//!
//! Classification of a worker's transcript tail (assistant messages only; a report is `<WORD>:` at
//! the start, markdown decoration tolerated): `GREEN` `PR` `BLOCKED` `STANDDOWN` `PROPOSAL`
//! `WORKING` protocol words, plus derived `ERR`, `IDLE`, `NOPROGRESS`, `GONE`. `BLOCKED` is sticky
//! (a later `WORKING` heartbeat does not clear it); `GREEN` / `STANDDOWN` / `PROPOSAL` are terminal.
use crate::store::atomic_write;
use crate::types::{Block, Message, Role};
use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const PROTO_TAGS: &[&str] = &["GREEN", "PR", "BLOCKED", "STANDDOWN", "PROPOSAL", "WORKING"];
pub const TERMINAL_TAGS: &[&str] = &["GREEN", "STANDDOWN", "PROPOSAL"];
pub const STICKY_TAGS: &[&str] = &["BLOCKED"];
pub const HEARTBEAT_TAGS: &[&str] = &["WORKING"];
pub const IDLE_TAG: &str = "IDLE";
pub const NOPROGRESS_TAG: &str = "NOPROGRESS";

pub const DEFAULT_ERR_RES: &[&str] = &["is throttling", "dispatch failure", "initialize timed out"];
pub const DEFAULT_INIT_TIMEOUT_RES: &[&str] = &["initialize timed out"];
pub const DEFAULT_WATCHDOG_RES: &[&str] = &[
    r"\[Tool stall\b.*automatic recovery\]",
    r"\[Stalled turn\b.*automatic recovery\]",
    r"error: tool stall",
    r"tool stalled\b.*no data for",
];
const EXPIRING_TAGS: &[&str] = &[IDLE_TAG, NOPROGRESS_TAG];

fn is_payload(tag: &str) -> bool {
    PROTO_TAGS.contains(&tag) && !HEARTBEAT_TAGS.contains(&tag)
}

// ---------------------------------------------------------------------------------------------
// Tag reading

/// The protocol tag `text` reports, with leading markdown decoration (`**BLOCKED:**`, `- PR:`,
/// `> GREEN:`, `1. WORKING:`) ignored. Only the front is normalised, so a bolded word mid-sentence
/// sets no tag.
pub fn proto_tag(text: &str) -> Option<&'static str> {
    let mut s = text;
    loop {
        let t = s.trim_start_matches(|c: char| c.is_whitespace() || ">#*_~`+-".contains(c));
        let digits = t.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && t[digits..].starts_with(['.', ')']) {
            s = &t[digits + 1..];
            continue;
        }
        s = t;
        break;
    }
    let mut tags: Vec<&&str> = PROTO_TAGS.iter().collect();
    tags.sort_by_key(|w| std::cmp::Reverse(w.len()));
    for w in tags {
        if let Some(rest) = s.strip_prefix(*w) {
            if rest.trim_start().starts_with(':') {
                return Some(w);
            }
        }
    }
    None
}

fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..12].to_string()
}

fn key_ok(k: &str) -> bool {
    !k.is_empty()
        && k.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
}

/// The session produced a row: an assistant message, or a user row made only of tool results
/// (tool activity). An inbound nudge or user text never counts, so a supervisor's own nudge cannot
/// read as worker progress.
fn is_own_row(m: &Message) -> bool {
    match m.role {
        Role::Assistant => true,
        Role::User => {
            !m.content.is_empty()
                && m.content
                    .iter()
                    .all(|b| matches!(b, Block::ToolResult { .. }))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Config

#[derive(Debug, Clone)]
pub struct ProbeConfig {
    pub sessions: Vec<String>,
    pub tail_bytes: usize,
    pub idle_secs: u64,
    pub err_res: Vec<Regex>,
    pub init_timeout_res: Vec<Regex>,
    pub watchdog_res: Vec<Regex>,
    pub banned_process_res: Option<Vec<Regex>>,
    pub argv_runner_detection: bool,
    pub fleet_worktrees: Vec<PathBuf>,
}

fn regexes(v: &Value, field: &str, default: &[&str]) -> Result<Vec<Regex>> {
    let pats: Vec<String> = match v.get(field) {
        None => default.iter().map(|s| s.to_string()).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(String::from)
                    .ok_or_else(|| anyhow!("malformed config: `{field}` must hold strings"))
            })
            .collect::<Result<_>>()?,
        Some(_) => bail!("malformed config: `{field}` must be a list of regexes"),
    };
    pats.iter()
        .map(|p| {
            Regex::new(&format!("(?i){p}"))
                .map_err(|e| anyhow!("malformed config: bad regex `{p}` in `{field}`: {e}"))
        })
        .collect()
}

impl ProbeConfig {
    pub fn from_value(v: &Value) -> Result<Self> {
        if !v.is_object() {
            bail!("malformed config: expected a JSON object");
        }
        let sessions: Vec<String> = match v.get("sessions") {
            None => vec![],
            Some(Value::Array(a)) => a
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(String::from)
                        .ok_or_else(|| anyhow!("malformed config: `sessions` must hold strings"))
                })
                .collect::<Result<_>>()?,
            Some(_) => bail!("malformed config: `sessions` must be a list"),
        };
        if let Some(bad) = sessions.iter().find(|k| !key_ok(k)) {
            bail!("malformed config: `{bad}` is not a session key (one path-safe token)");
        }
        let uint = |f: &str, d: u64| -> Result<u64> {
            match v.get(f) {
                None => Ok(d),
                Some(x) => x
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| anyhow!("malformed config: `{f}` must be a positive integer")),
            }
        };
        let banned = match v.get("banned_process_res") {
            None => None,
            Some(_) => Some(regexes(v, "banned_process_res", &[])?),
        };
        let argv_runner_detection = match v.get("argv_runner_detection") {
            None => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("malformed config: `argv_runner_detection` must be a boolean"),
        };
        let fleet_worktrees = match v.get("fleet_worktrees") {
            None => vec![],
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|x| x.as_str().map(PathBuf::from))
                .collect(),
            Some(_) => bail!("malformed config: `fleet_worktrees` must be a list of paths"),
        };
        Ok(Self {
            sessions,
            tail_bytes: uint("tail_bytes", 200_000)? as usize,
            idle_secs: uint("idle_secs", 900)?,
            err_res: regexes(v, "err_res", DEFAULT_ERR_RES)?,
            init_timeout_res: regexes(v, "init_timeout_res", DEFAULT_INIT_TIMEOUT_RES)?,
            watchdog_res: regexes(v, "watchdog_res", DEFAULT_WATCHDOG_RES)?,
            banned_process_res: banned,
            argv_runner_detection,
            fleet_worktrees,
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| anyhow!("malformed config: {e}"))?;
        Self::from_value(&v)
    }
}

// ---------------------------------------------------------------------------------------------
// Transcript reading and classification

pub struct Tail {
    pub messages: Vec<Message>,
    /// Rows the session itself produced, counted from the start of the file.
    pub index: Option<u64>,
}

/// Parse the last `max_bytes` of a transcript (a torn first line is dropped) and count own rows
/// over the whole file.
pub fn read_tail(path: &Path, max_bytes: usize) -> Option<Tail> {
    let raw = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let mut produced = 0u64;
    for line in text.lines() {
        if let Ok(m) = serde_json::from_str::<Message>(line) {
            if is_own_row(&m) {
                produced += 1;
            }
        }
    }
    let window = if raw.len() > max_bytes {
        String::from_utf8_lossy(&raw[raw.len() - max_bytes..]).into_owned()
    } else {
        text.into_owned()
    };
    let messages = window
        .lines()
        .filter_map(|l| serde_json::from_str::<Message>(l).ok())
        .collect();
    Some(Tail {
        messages,
        index: produced.checked_sub(1),
    })
}

/// `(tag, tail_text)` for one session's tail. ERR takes precedence (an errored session must be
/// resumed first); otherwise a sticky report outlives later messages, then the newest report wins.
pub fn classify(msgs: &[Message], err_res: &[Regex]) -> (String, String) {
    let mut last_assistant = String::new();
    let mut newest: Option<(&'static str, String)> = None;
    let mut sticky: Option<(&'static str, String)> = None;
    for m in msgs.iter().rev().filter(|m| m.role == Role::Assistant) {
        let text = m.text().trim().to_string();
        if text.is_empty() {
            continue;
        }
        if last_assistant.is_empty() {
            last_assistant = text.clone();
        }
        let Some(tag) = proto_tag(&text) else {
            continue;
        };
        if newest.is_none() {
            newest = Some((tag, text.clone()));
        }
        if !HEARTBEAT_TAGS.contains(&tag) {
            sticky = Some((tag, text));
            break;
        }
    }
    if let Some(last) = msgs.last() {
        let t = last.text();
        if err_res.iter().any(|r| r.is_match(&t)) {
            return (
                "ERR".into(),
                if t.trim().is_empty() {
                    last_assistant
                } else {
                    t.trim().to_string()
                },
            );
        }
    }
    if let Some((t, text)) = sticky.clone() {
        if STICKY_TAGS.contains(&t) {
            return (t.into(), text);
        }
    }
    match newest {
        Some((t, text)) => (t.into(), text),
        None => ("-".into(), last_assistant),
    }
}

/// The newest non-heartbeat report when it is sticky (reaching past an error row).
fn sticky_pending(msgs: &[Message]) -> Option<(String, String)> {
    for m in msgs.iter().rev().filter(|m| m.role == Role::Assistant) {
        let text = m.text().trim().to_string();
        if text.is_empty() {
            continue;
        }
        match proto_tag(&text) {
            None => continue,
            Some(t) if HEARTBEAT_TAGS.contains(&t) => continue,
            Some(t) => return STICKY_TAGS.contains(&t).then(|| (t.to_string(), text)),
        }
    }
    None
}

/// Does anything the session said in this window match? The walk goes newest first and stops at
/// the first protocol report: a session that filed a report since the notice got a turn through, so
/// a healed failure does not stay counted for the whole window.
pub fn tail_matches(msgs: &[Message], pats: &[Regex]) -> bool {
    for m in msgs.iter().rev() {
        let t = m.text();
        if t.is_empty() {
            continue;
        }
        if m.role == Role::Assistant && proto_tag(t.trim()).is_some() {
            return false;
        }
        if pats.iter().any(|p| p.is_match(&t)) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------
// Handled-set state

#[derive(Debug, Clone, Default)]
pub struct State {
    pub handled: Map<String, Value>,
    /// Production index seen at the previous cycle, per session.
    pub indexes: Map<String, Value>,
    /// The signal last fired per session (what `mark-handled` acknowledges).
    pub seen: Map<String, Value>,
}

pub fn state_path(config: &Path) -> PathBuf {
    let mut n = config
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    n.push(".state.json");
    config.with_file_name(n)
}

impl State {
    fn from_text(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let o = v.as_object()?;
        let m = |k: &str| {
            o.get(k)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        Some(State {
            handled: m("handled"),
            indexes: m("indexes"),
            seen: m("seen"),
        })
    }
    /// Tolerant read for the patrol: missing, unreadable or corrupt reads as empty (the worst case
    /// is a handled signal firing again, never a crashed cycle).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| Self::from_text(&t))
            .unwrap_or_default()
    }
    /// Strict read for a write: a present file that cannot be read or is not JSON is refused and
    /// left unchanged (writing past it would replace every recorded disposition). A missing file
    /// starts empty; JSON of the wrong shape holds nothing to lose and is replaced.
    pub fn load_strict(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => bail!("state file unreadable ({e}); left unchanged"),
            Ok(b) => {
                let t = String::from_utf8(b)
                    .map_err(|_| anyhow!("state file is not UTF-8; left unchanged"))?;
                if serde_json::from_str::<Value>(&t).is_err() {
                    bail!("state file is not valid JSON; left unchanged");
                }
                Ok(Self::from_text(&t).unwrap_or_default())
            }
        }
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        let v = json!({"handled": self.handled, "indexes": self.indexes, "seen": self.seen});
        atomic_write(path, serde_json::to_string_pretty(&v)?.as_bytes())
    }

    fn recorded_proto(&self, key: &str) -> Option<String> {
        let e = self.handled.get(key)?.as_object()?;
        if let Some(t) = e
            .get("settled")
            .and_then(|s| s.get("tag"))
            .and_then(Value::as_str)
        {
            return Some(t.to_string());
        }
        e.get("tag")
            .and_then(Value::as_str)
            .filter(|t| is_payload(t))
            .map(String::from)
    }

    fn suppressed(&self, key: &str, tag: &str, dig: &str, idle_secs: u64, now: f64) -> bool {
        let Some(e) = self.handled.get(key).and_then(Value::as_object) else {
            return false;
        };
        if let Some(s) = e.get("settled") {
            if s.get("tag").and_then(Value::as_str) == Some(tag)
                && s.get("digest").and_then(Value::as_str) == Some(dig)
            {
                return true;
            }
        }
        if e.get("tag").and_then(Value::as_str) != Some(tag)
            || e.get("digest").and_then(Value::as_str) != Some(dig)
        {
            return false;
        }
        if EXPIRING_TAGS.contains(&tag) {
            return e
                .get("ts")
                .and_then(Value::as_f64)
                .is_some_and(|t| now - t < idle_secs as f64);
        }
        true
    }

    fn stalled_since_disposition(
        &self,
        key: &str,
        index: Option<u64>,
        idle_secs: u64,
        now: f64,
    ) -> bool {
        let (Some(index), Some(e)) = (index, self.handled.get(key).and_then(Value::as_object))
        else {
            return false;
        };
        e.get("index").and_then(Value::as_u64) == Some(index)
            && e.get("ts")
                .and_then(Value::as_f64)
                .is_some_and(|t| now - t >= idle_secs as f64)
    }

    /// Acknowledge the signal last fired for `key`. `tag` must match it.
    pub fn mark_handled(&mut self, key: &str, tag: &str, now: f64) -> Result<()> {
        let seen = self
            .seen
            .get(key)
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("nothing to mark: `{key}` has not fired"))?;
        if seen.get("tag").and_then(Value::as_str) != Some(tag) {
            bail!(
                "nothing to mark: the last signal for `{key}` is {}, not {tag}",
                seen.get("tag").and_then(Value::as_str).unwrap_or("?")
            );
        }
        let dig = seen.get("digest").cloned().unwrap_or(Value::Null);
        let index = seen.get("index").cloned().unwrap_or(Value::Null);
        let mut entry = Map::new();
        entry.insert("tag".into(), json!(tag));
        entry.insert("digest".into(), dig.clone());
        entry.insert("ts".into(), json!(now));
        entry.insert("index".into(), index);
        // A payload disposition survives every later condition mark (an answered ruling must not
        // re-present because IDLE was dispositioned afterwards).
        if is_payload(tag) {
            entry.insert("settled".into(), json!({"tag": tag, "digest": dig}));
        } else if let Some(s) = self.handled.get(key).and_then(|e| e.get("settled")) {
            entry.insert("settled".into(), s.clone());
        }
        self.handled.insert(key.to_string(), Value::Object(entry));
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Banned processes

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Banned {
    pub pid: u32,
    pub rule: String,
    pub scope: &'static str,
    pub cwd: &'static str,
    pub cmd: String,
}

const BUILTIN_PYTEST_RE: &str =
    r"\bpytest\b.*\s(?:-n\s*(?:[2-9]|[1-9]\d+)|--numprocesses[=\s]+(?:[2-9]|[1-9]\d+))\b";
const BUILTIN_VITEST_RE: &str = r"\bvitest\s+run\b";
const ARGV_RULE: &str = "argv:pytest-runner-uncapped";

fn base(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

fn is_pytest_program(tok: &str) -> bool {
    let b = base(tok).to_ascii_lowercase();
    let b = b.strip_suffix(".exe").unwrap_or(&b);
    if b == "pytest" || b == "py.test" {
        return true;
    }
    for pre in ["pytest-", "py.test-"] {
        if let Some(v) = b.strip_prefix(pre) {
            return !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.');
        }
    }
    false
}

/// Explicit worker count of a pytest-style argv (`-n 4`, `-n4`, `--numprocesses=4`); `auto`,
/// `logical`, `0` and `1` are not counts of 2 or more.
pub fn worker_count(argv: &[String]) -> Option<u64> {
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        let val = if a == "-n" || a == "--numprocesses" {
            argv.get(i + 1).map(String::as_str)
        } else if let Some(v) = a.strip_prefix("--numprocesses=") {
            Some(v)
        } else {
            a.strip_prefix("-n")
                .filter(|v| !v.is_empty() && !a.starts_with("--"))
        };
        if let Some(v) = val {
            return v.parse::<u64>().ok();
        }
        i += 1;
    }
    None
}

/// Program names and flag names only: values, paths and URLs (which can carry credentials) are
/// withheld.
fn redact_cmd(argv: &[String]) -> String {
    let mut out = vec![];
    for (i, a) in argv.iter().enumerate() {
        if i == 0 {
            out.push(base(a).to_string());
        } else if let Some(f) = a.strip_prefix("--") {
            out.push(format!("--{}", f.split('=').next().unwrap_or("")));
        } else if a.starts_with('-') && a.len() > 1 {
            out.push(a.chars().take(2).collect());
        } else if a == "pytest" || a == "vitest" || a == "run" {
            out.push(a.clone());
        }
    }
    out.join(" ")
}

fn scope_of(argv: &[String]) -> &'static str {
    let mut positional = 0;
    let mut skip = false;
    for a in argv.iter().skip(1) {
        if skip {
            skip = false;
            continue;
        }
        if a == "-n" || a == "--numprocesses" || a == "-m" || a == "-k" || a == "-c" {
            skip = true;
        } else if !a.starts_with('-') && a != "pytest" && a != "vitest" && a != "run" {
            positional += 1;
        }
    }
    if positional > 0 {
        "paths"
    } else {
        "suite"
    }
}

fn classify_cwd(cwd: &Option<PathBuf>, fleet: &[PathBuf]) -> &'static str {
    match cwd {
        None => "unknown",
        Some(c) => {
            if fleet.iter().any(|f| c.starts_with(f)) {
                "fleet"
            } else {
                "foreign"
            }
        }
    }
}

/// Scan a process list for banned runs. `rules` replaces the built-in regexes when given.
pub fn scan_banned(
    procs: &[Proc],
    rules: Option<&[Regex]>,
    argv_detection: bool,
    fleet: &[PathBuf],
) -> Vec<Banned> {
    let builtin = [
        Regex::new(&format!("(?i){BUILTIN_PYTEST_RE}")).unwrap(),
        Regex::new(&format!("(?i){BUILTIN_VITEST_RE}")).unwrap(),
    ];
    let mut out = vec![];
    for p in procs {
        if p.argv.is_empty() {
            continue;
        }
        let line = p.argv.join(" ");
        let mut rule: Option<String> = None;
        match rules {
            Some(rs) => {
                if let Some(r) = rs.iter().find(|r| r.is_match(&line)) {
                    rule = Some(r.as_str().trim_start_matches("(?i)").to_string());
                }
            }
            None => {
                if builtin[0].is_match(&line) {
                    rule = Some(BUILTIN_PYTEST_RE.into());
                } else if builtin[1].is_match(&line)
                    && !["--maxworkers", "--max-workers", "--no-file-parallelism"]
                        .iter()
                        .any(|f| line.to_ascii_lowercase().contains(f))
                {
                    rule = Some(BUILTIN_VITEST_RE.into());
                }
            }
        }
        if rule.is_none() && argv_detection && rules.is_none() {
            let prog_is_pytest = p.argv.iter().take(3).any(|t| is_pytest_program(t))
                || (p.argv.len() >= 3 && p.argv[1] == "-m" && p.argv[2] == "pytest");
            if prog_is_pytest && worker_count(&p.argv).is_some_and(|n| n >= 2) {
                rule = Some(ARGV_RULE.into());
            }
        }
        if let Some(rule) = rule {
            out.push(Banned {
                pid: p.pid,
                rule,
                scope: scope_of(&p.argv),
                cwd: classify_cwd(&p.cwd, fleet),
                cmd: redact_cmd(&p.argv),
            });
        }
    }
    out
}

/// The kernel's process table (Linux `/proc`); `None` where it does not exist, so "no scan" is
/// never reported as a count of zero.
pub fn list_procs() -> Option<Vec<Proc>> {
    match list_procs_proc() {
        Some(v) => Some(v),
        None => list_procs_ps(),
    }
}

/// Parse `ps -axo pid=,args=` output (macOS/BSD: no `/proc`). `ps` flattens argv to one string,
/// so it is split on whitespace, which is enough for the ban rules.
pub fn parse_ps(out: &str, cwds: &std::collections::HashMap<u32, PathBuf>) -> Vec<Proc> {
    out.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, rest) = l.split_once(char::is_whitespace)?;
            let pid: u32 = pid.parse().ok()?;
            let argv: Vec<String> = rest.split_whitespace().map(String::from).collect();
            (!argv.is_empty()).then(|| Proc {
                pid,
                argv,
                cwd: cwds.get(&pid).cloned(),
            })
        })
        .collect()
}

/// Parse `lsof -d cwd -Fpn` field output into pid -> cwd.
pub fn parse_lsof_cwds(out: &str) -> std::collections::HashMap<u32, PathBuf> {
    let mut m = std::collections::HashMap::new();
    let mut pid = None;
    for l in out.lines() {
        if let Some(p) = l.strip_prefix('p') {
            pid = p.parse::<u32>().ok();
        } else if let (Some(n), Some(p)) = (l.strip_prefix('n'), pid) {
            m.insert(p, PathBuf::from(n));
        }
    }
    m
}

fn list_procs_ps() -> Option<Vec<Proc>> {
    let out = std::process::Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let cwds = std::process::Command::new("lsof")
        .args(["-d", "cwd", "-Fpn"])
        .output()
        .ok()
        .map(|o| parse_lsof_cwds(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    Some(parse_ps(&String::from_utf8_lossy(&out.stdout), &cwds))
}

fn list_procs_proc() -> Option<Vec<Proc>> {
    let rd = std::fs::read_dir("/proc").ok()?;
    let mut out = vec![];
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let cwd = std::fs::read_link(e.path().join("cwd")).ok();
        out.push(Proc { pid, argv, cwd });
    }
    Some(out)
}

/// 1-minute load average where the host reports one.
pub fn load_avg() -> Option<f64> {
    if let Ok(t) = std::fs::read_to_string("/proc/loadavg") {
        return t.split_whitespace().next()?.parse().ok();
    }
    let out = std::process::Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()?;
    parse_sysctl_load(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_sysctl_load(s: &str) -> Option<f64> {
    s.trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace())
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

// ---------------------------------------------------------------------------------------------
// One patrol cycle

#[derive(Debug, Clone, PartialEq)]
pub struct Fired {
    pub key: String,
    pub tag: String,
    pub digest: String,
    pub index: Option<u64>,
    pub age_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub watched: usize,
    pub fired: Vec<Fired>,
    pub init_timeouts: usize,
    pub watchdogs: usize,
    pub load: Option<f64>,
    /// `None` = no process table on this host (printed `n/a`).
    pub banned: Option<Vec<Banned>>,
}

impl Report {
    /// Metadata-only lines: one per fired signal, one per banned run, then the `OK` summary.
    pub fn render(&self) -> String {
        let mut lines = vec![];
        for f in &self.fired {
            lines.push(format!(
                "FIRE key={} tag={} i={} age={} digest={}",
                f.key,
                f.tag,
                f.index.map(|i| i.to_string()).unwrap_or_else(|| "?".into()),
                f.age_secs
                    .map(|a| format!("{a}s"))
                    .unwrap_or_else(|| "?".into()),
                f.digest
            ));
        }
        if let Some(b) = &self.banned {
            for x in b {
                lines.push(format!(
                    "BANNED pid={} rule={} scope={} cwd={} cmd={}",
                    x.pid, x.rule, x.scope, x.cwd, x.cmd
                ));
            }
        }
        let (banned, foreign) = match &self.banned {
            Some(b) => (
                b.iter().filter(|x| x.cwd == "fleet").count().to_string(),
                b.iter().filter(|x| x.cwd != "fleet").count().to_string(),
            ),
            None => ("n/a".into(), "n/a".into()),
        };
        lines.push(format!(
            "OK watched={} fired={} | deliver init-timeout {}, watchdog {} | load {} | banned {banned} | foreign {foreign}",
            self.watched,
            self.fired.len(),
            self.init_timeouts,
            self.watchdogs,
            self.load.map(|l| format!("{l:.2}")).unwrap_or_else(|| "n/a".into()),
        ));
        lines.join("\n")
    }
}

fn epoch(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Run one cycle over `sessions_dir`, updating `state` (indexes and last-fired signals).
pub fn cycle(
    cfg: &ProbeConfig,
    state: &mut State,
    sessions_dir: &Path,
    now: SystemTime,
    procs: Option<&[Proc]>,
    load: Option<f64>,
) -> Report {
    let now_s = epoch(now);
    let mut report = Report {
        watched: cfg.sessions.len(),
        fired: vec![],
        init_timeouts: 0,
        watchdogs: 0,
        load,
        banned: procs.map(|p| {
            scan_banned(
                p,
                cfg.banned_process_res.as_deref(),
                cfg.argv_runner_detection,
                &cfg.fleet_worktrees,
            )
        }),
    };
    for key in &cfg.sessions {
        let path = sessions_dir.join(format!("{key}.jsonl"));
        let Some(tail) = read_tail(&path, cfg.tail_bytes) else {
            let dig = digest("gone");
            if !state.suppressed(key, "GONE", &dig, cfg.idle_secs, now_s) {
                report.fired.push(Fired {
                    key: key.clone(),
                    tag: "GONE".into(),
                    digest: dig.clone(),
                    index: None,
                    age_secs: None,
                });
                state
                    .seen
                    .insert(key.clone(), json!({"tag":"GONE","digest":dig,"index":null}));
            }
            continue;
        };
        let age = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|d| d.as_secs());
        if tail_matches(&tail.messages, &cfg.init_timeout_res) {
            report.init_timeouts += 1;
        }
        if tail_matches(&tail.messages, &cfg.watchdog_res) {
            report.watchdogs += 1;
        }
        let (tag, text) = classify(&tail.messages, &cfg.err_res);
        // An errored session is resumed first; a sticky report beneath it waits one cycle.
        let _deferred = (tag == "ERR")
            .then(|| sticky_pending(&tail.messages))
            .flatten();
        let recorded = state.recorded_proto(key);
        let terminal = TERMINAL_TAGS.contains(&tag.as_str())
            || recorded
                .as_deref()
                .is_some_and(|t| TERMINAL_TAGS.contains(&t));
        let prev_index = state.indexes.get(key).and_then(Value::as_u64);

        let mut candidates: Vec<(String, String)> = vec![];
        if tag == "ERR" || (is_payload(&tag) && tag != "-") {
            candidates.push((tag.clone(), digest(&text)));
        }
        if !terminal {
            let no_progress = tail.index.is_some()
                && (prev_index == tail.index
                    || state.stalled_since_disposition(key, tail.index, cfg.idle_secs, now_s));
            if no_progress {
                candidates.push((
                    NOPROGRESS_TAG.into(),
                    digest(&format!("noprogress:{:?}", tail.index)),
                ));
            }
            if age.is_some_and(|a| a >= cfg.idle_secs) {
                candidates.push((IDLE_TAG.into(), digest("idle")));
            }
        }
        if let Some((t, d)) = candidates
            .into_iter()
            .find(|(t, d)| !state.suppressed(key, t, d, cfg.idle_secs, now_s))
        {
            state.seen.insert(
                key.clone(),
                json!({"tag": t, "digest": d, "index": tail.index}),
            );
            report.fired.push(Fired {
                key: key.clone(),
                tag: t,
                digest: d,
                index: tail.index,
                age_secs: age,
            });
        }
        match tail.index {
            Some(i) => state.indexes.insert(key.clone(), json!(i)),
            None => state.indexes.remove(key),
        };
    }
    report
}

/// Run a cycle against the real sessions dir and process table, persisting state.
pub fn run_cycle(config: &Path) -> Result<Report> {
    run_cycle_in(config, &crate::paths::sessions_dir())
}

pub fn run_cycle_in(config: &Path, sessions_dir: &Path) -> Result<Report> {
    let cfg = ProbeConfig::load(config)?;
    let sp = state_path(config);
    let mut state = State::load(&sp);
    let procs = list_procs();
    let report = cycle(
        &cfg,
        &mut state,
        sessions_dir,
        SystemTime::now(),
        procs.as_deref(),
        load_avg(),
    );
    state.save(&sp)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::Duration;

    fn msg(role: Role, t: &str) -> String {
        let m = Message {
            role,
            content: vec![Block::Text { text: t.into() }],
        };
        serde_json::to_string(&m).unwrap()
    }
    fn tool_result() -> String {
        serde_json::to_string(&Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "t".into(),
                content: "ok".into(),
                is_error: false,
            }],
        })
        .unwrap()
    }
    fn write(dir: &Path, key: &str, rows: &[String]) -> PathBuf {
        let p = dir.join(format!("{key}.jsonl"));
        std::fs::write(&p, rows.join("\n") + "\n").unwrap();
        p
    }
    fn cfg(keys: &[&str], idle: u64) -> ProbeConfig {
        ProbeConfig::from_value(&json!({"sessions": keys, "idle_secs": idle})).unwrap()
    }
    fn a(t: &str) -> String {
        msg(Role::Assistant, t)
    }
    fn u(t: &str) -> String {
        msg(Role::User, t)
    }

    #[test]
    fn proto_tags_tolerate_decoration_but_need_the_colon() {
        for (s, want) in [
            ("GREEN: done", Some("GREEN")),
            ("**BLOCKED:** need a ruling", Some("BLOCKED")),
            ("- PR: #12", Some("PR")),
            ("> 1. WORKING: tests", Some("WORKING")),
            ("PROPOSAL : x", Some("PROPOSAL")),
            ("PR #12 is open", None),
            ("the GREEN: is mid-sentence", None),
            ("STANDDOWN: item already fixed", Some("STANDDOWN")),
        ] {
            assert_eq!(proto_tag(s), want, "{s}");
        }
    }

    #[test]
    fn sticky_blocked_outlives_heartbeats_and_newest_report_wins() {
        let r = |rows: &[&str]| -> Vec<Message> {
            rows.iter().map(|t| Message::assistant_text(*t)).collect()
        };
        let none: Vec<Regex> = vec![];
        let (t, text) = classify(
            &r(&["BLOCKED: need help", "WORKING: still on it", "WORKING: yes"]),
            &none,
        );
        assert_eq!(
            (t.as_str(), text.as_str()),
            ("BLOCKED", "BLOCKED: need help")
        );
        assert_eq!(
            classify(&r(&["BLOCKED: x", "PR: #3 opened"]), &none).0,
            "PR"
        );
        assert_eq!(classify(&r(&["WORKING: a"]), &none).0, "WORKING");
        assert_eq!(classify(&r(&["just prose"]), &none).0, "-");
        let err = vec![Regex::new("(?i)is throttling").unwrap()];
        assert_eq!(
            classify(&r(&["PR: #3", "Bedrock is throttling requests"]), &err).0,
            "ERR"
        );
    }

    #[test]
    fn own_row_index_ignores_nudges_and_counts_tool_rows() {
        let d = tempfile::tempdir().unwrap();
        let p = write(
            d.path(),
            "w1",
            &[
                u("task"),
                a("WORKING: go"),
                tool_result(),
                u("nudge please"),
                a("WORKING: ok"),
            ],
        );
        let t = read_tail(&p, 200_000).unwrap();
        assert_eq!(
            t.index,
            Some(2),
            "3 own rows -> index 2; the nudge and the seed do not count"
        );
        // The index counts from the start of the file even when the tail window is small.
        let t = read_tail(&p, 100).unwrap();
        assert_eq!(t.index, Some(2));
        assert!(t.messages.len() < 5);
        let empty = write(d.path(), "w2", &[u("only a seed")]);
        assert_eq!(read_tail(&empty, 1000).unwrap().index, None);
        assert!(read_tail(&d.path().join("missing.jsonl"), 10).is_none());
    }

    #[test]
    fn cycle_fires_reports_once_and_quiet_cycle_is_ok_only() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "w1", &[u("go"), a("PR: #5 opened")]);
        write(d.path(), "w2", &[u("go"), a("WORKING: on it")]);
        let c = cfg(&["w1", "w2"], 100_000);
        let mut st = State::default();
        let now = SystemTime::now();
        let r = cycle(&c, &mut st, d.path(), now, None, Some(0.5));
        assert_eq!(r.fired.len(), 1);
        assert_eq!(
            (r.fired[0].key.as_str(), r.fired[0].tag.as_str()),
            ("w1", "PR")
        );
        // Handled: the same report stays quiet.
        st.mark_handled("w1", "PR", epoch(now)).unwrap();
        // Both workers made progress (a tool row) without changing their reports.
        write(
            d.path(),
            "w1",
            &[u("go"), a("PR: #5 opened"), tool_result()],
        );
        write(
            d.path(),
            "w2",
            &[u("go"), a("WORKING: on it"), tool_result()],
        );
        let r2 = cycle(&c, &mut st, d.path(), now, None, None);
        assert!(r2.fired.is_empty());
        let out = r2.render();
        assert!(out.starts_with("OK watched=2 fired=0"), "{out}");
        assert!(out.contains("banned n/a | foreign n/a"));
        assert!(out.contains("load n/a"));
        // A new report re-fires.
        write(
            d.path(),
            "w1",
            &[u("go"), a("PR: #5 opened"), a("GREEN: all checks pass")],
        );
        let r3 = cycle(&c, &mut st, d.path(), now, None, None);
        assert_eq!(r3.fired[0].tag, "GREEN");
    }

    #[test]
    fn terminal_workers_never_idle_and_output_has_no_transcript_text() {
        let d = tempfile::tempdir().unwrap();
        let p = write(
            d.path(),
            "w1",
            &[u("go"), a("GREEN: secret-ish detail here")],
        );
        let f = File::options().write(true).open(&p).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(10_000))
            .unwrap();
        let c = cfg(&["w1"], 60);
        let mut st = State::default();
        let r = cycle(&c, &mut st, d.path(), SystemTime::now(), None, None);
        assert_eq!(r.fired.len(), 1);
        assert_eq!(
            r.fired[0].tag, "GREEN",
            "terminal report fires, IDLE does not"
        );
        assert!(!r.render().contains("secret-ish"));
        // Dispositioned terminal worker stays silent even though the file is old.
        st.mark_handled("w1", "GREEN", epoch(SystemTime::now()))
            .unwrap();
        assert!(cycle(&c, &mut st, d.path(), SystemTime::now(), None, None)
            .fired
            .is_empty());
    }

    #[test]
    fn idle_fires_after_the_budget_and_expires_its_disposition() {
        let d = tempfile::tempdir().unwrap();
        let p = write(d.path(), "w1", &[u("go"), a("WORKING: a")]);
        File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(500))
            .unwrap();
        let c = cfg(&["w1"], 300);
        let mut st = State::default();
        let now = SystemTime::now();
        // First cycle: no previous index, so only IDLE can fire.
        let r = cycle(&c, &mut st, d.path(), now, None, None);
        assert_eq!(r.fired[0].tag, "IDLE");
        st.mark_handled("w1", "IDLE", epoch(now)).unwrap();
        // Right after the mark: suppressed for index and idle (same digest). The no-progress
        // reading also fires for an unchanged index, so only the *idle* tag is quiet here.
        let r = cycle(&c, &mut st, d.path(), now, None, None);
        assert!(r.fired.iter().all(|f| f.tag != "IDLE"));
        // One idle budget later the condition re-alerts.
        let later = now + Duration::from_secs(301);
        let r = cycle(&c, &mut st, d.path(), later, None, None);
        assert!(r
            .fired
            .iter()
            .any(|f| f.tag == "IDLE" || f.tag == "NOPROGRESS"));
    }

    #[test]
    fn noprogress_fires_when_the_index_does_not_move() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "w1", &[u("go"), a("WORKING: a")]);
        let c = cfg(&["w1"], 100_000);
        let mut st = State::default();
        let now = SystemTime::now();
        assert!(cycle(&c, &mut st, d.path(), now, None, None)
            .fired
            .is_empty());
        let r = cycle(&c, &mut st, d.path(), now, None, None);
        assert_eq!(r.fired[0].tag, "NOPROGRESS");
        // A supervisor nudge is not progress...
        write(d.path(), "w1", &[u("go"), a("WORKING: a"), u("nudge")]);
        assert_eq!(
            cycle(&c, &mut st, d.path(), now, None, None).fired[0].tag,
            "NOPROGRESS"
        );
        // ...a worker row is.
        write(
            d.path(),
            "w1",
            &[u("go"), a("WORKING: a"), u("nudge"), a("WORKING: b")],
        );
        assert!(cycle(&c, &mut st, d.path(), now, None, None)
            .fired
            .is_empty());
    }

    #[test]
    fn gone_err_and_blocked_and_delivery_counters() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "e1",
            &[u("go"), a("PR: #1"), a("initialize timed out on respawn")],
        );
        write(
            d.path(),
            "b1",
            &[u("go"), a("BLOCKED: need a ruling"), a("WORKING: waiting")],
        );
        write(
            d.path(),
            "s1",
            &[u("go"), a("[Tool stall 300s - automatic recovery]")],
        );
        let c = cfg(&["e1", "b1", "s1", "nope"], 100_000);
        let mut st = State::default();
        let r = cycle(&c, &mut st, d.path(), SystemTime::now(), None, None);
        let tag = |k: &str| r.fired.iter().find(|f| f.key == k).map(|f| f.tag.clone());
        assert_eq!(tag("e1").as_deref(), Some("ERR"));
        assert_eq!(tag("b1").as_deref(), Some("BLOCKED"));
        assert_eq!(tag("nope").as_deref(), Some("GONE"));
        assert_eq!((r.init_timeouts, r.watchdogs), (1, 1));
        // Answering BLOCKED persists even after IDLE is later dispositioned.
        st.mark_handled("b1", "BLOCKED", 1.0).unwrap();
        st.seen
            .insert("b1".into(), json!({"tag":"IDLE","digest":"x","index":1}));
        st.mark_handled("b1", "IDLE", 2.0).unwrap();
        assert_eq!(st.recorded_proto("b1").as_deref(), Some("BLOCKED"));
        assert!(st.mark_handled("b1", "GREEN", 3.0).is_err());
        assert!(st.mark_handled("zzz", "GREEN", 3.0).is_err());
    }

    #[test]
    fn healed_failure_stops_counting() {
        let msgs = |rows: &[(Role, &str)]| -> Vec<Message> {
            rows.iter()
                .map(|(r, t)| Message {
                    role: *r,
                    content: vec![Block::Text { text: (*t).into() }],
                })
                .collect()
        };
        let p = vec![Regex::new("initialize timed out").unwrap()];
        assert!(tail_matches(
            &msgs(&[(Role::Assistant, "initialize timed out")]),
            &p
        ));
        // A recovery report quoting the notice is a report: it ends the count.
        assert!(!tail_matches(
            &msgs(&[
                (Role::Assistant, "initialize timed out"),
                (
                    Role::Assistant,
                    "WORKING: back up after initialize timed out"
                )
            ]),
            &p
        ));
    }

    #[test]
    fn config_validation_names_the_problem() {
        assert!(ProbeConfig::from_value(&json!({"err_res":["("]}))
            .unwrap_err()
            .to_string()
            .contains("bad regex `(`"));
        assert!(ProbeConfig::from_value(&json!({"sessions":["../etc/x"]})).is_err());
        assert!(ProbeConfig::from_value(&json!({"sessions":[1]})).is_err());
        assert!(ProbeConfig::from_value(&json!({"argv_runner_detection":"yes"})).is_err());
        assert!(ProbeConfig::from_value(&json!({"idle_secs":0})).is_err());
        let c = ProbeConfig::from_value(&json!({})).unwrap();
        assert!(c.argv_runner_detection && c.sessions.is_empty() && c.tail_bytes == 200_000);
    }

    #[test]
    fn state_strict_read_refuses_corruption_and_loose_read_forgives() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("probe-config.json.state.json");
        assert!(State::load_strict(&p).unwrap().handled.is_empty());
        std::fs::write(&p, "{broken").unwrap();
        assert!(State::load(&p).handled.is_empty());
        assert!(State::load_strict(&p).is_err());
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "{broken",
            "left unchanged"
        );
        std::fs::write(&p, "[1,2]").unwrap();
        assert!(
            State::load_strict(&p).unwrap().handled.is_empty(),
            "wrong shape holds nothing to lose"
        );
        let mut st = State::default();
        st.handled.insert("k".into(), json!({"tag":"PR"}));
        st.save(&p).unwrap();
        assert_eq!(State::load(&p).handled.len(), 1);
        assert_eq!(
            state_path(Path::new("/x/probe-config.json")),
            Path::new("/x/probe-config.json.state.json")
        );
    }

    fn proc(pid: u32, cwd: Option<&str>, argv: &[&str]) -> Proc {
        Proc {
            pid,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.map(PathBuf::from),
        }
    }

    #[test]
    fn ps_and_lsof_output_feeds_the_banned_scan() {
        let cwds = parse_lsof_cwds("p100\nn/work/fleet/w1\np200\nn/home/me\nfgarbage\n");
        assert_eq!(cwds[&100], PathBuf::from("/work/fleet/w1"));
        let ps =
            "  100 /usr/bin/python3 -m pytest -n 4 tests/\n  200 vim notes.txt\n  300 \nxx bad\n";
        let procs = parse_ps(ps, &cwds);
        assert_eq!(procs.len(), 2, "{procs:?}");
        assert_eq!(procs[0].cwd, Some(PathBuf::from("/work/fleet/w1")));
        let b = scan_banned(&procs, None, true, &[PathBuf::from("/work/fleet")]);
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].pid, b[0].cwd), (100, "fleet"));
        assert!(b[0].rule.contains("pytest"), "{}", b[0].rule);
        // The live host scan yields a table on macOS and Linux alike.
        if cfg!(unix) {
            assert!(list_procs().map(|p| !p.is_empty()).unwrap_or(false));
        }
    }

    #[test]
    fn banned_pytest_workers_vitest_and_argv_shapes() {
        let fleet = vec![PathBuf::from("/wt")];
        let procs = vec![
            proc(
                1,
                Some("/wt/a"),
                &["python", "-m", "pytest", "-n", "4", "tests/"],
            ),
            proc(2, Some("/wt/a"), &["pytest", "-n", "1"]),
            proc(3, Some("/elsewhere"), &["pytest", "-n", "auto"]),
            proc(4, None, &["/usr/bin/py.test", "-n8"]),
            proc(5, Some("/wt/b"), &["py.test-3", "--numprocesses=2"]),
            proc(6, Some("/wt/b"), &["npx", "vitest", "run"]),
            proc(
                7,
                Some("/wt/b"),
                &["npx", "vitest", "run", "--maxWorkers=2"],
            ),
            proc(8, Some("/wt/b"), &["bash", "-c", "echo pytest -n 4"]),
        ];
        let b = scan_banned(&procs, None, true, &fleet);
        let got: Vec<(u32, &str, &str)> =
            b.iter().map(|x| (x.pid, x.rule.as_str(), x.cwd)).collect();
        assert!(got.contains(&(1, BUILTIN_PYTEST_RE, "fleet")), "{got:?}");
        assert!(
            got.iter()
                .any(|g| g.0 == 4 && g.1 == ARGV_RULE && g.2 == "unknown"),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|g| g.0 == 5 && g.1 == ARGV_RULE && g.2 == "fleet"),
            "{got:?}"
        );
        assert!(
            got.iter().any(|g| g.0 == 6 && g.1 == BUILTIN_VITEST_RE),
            "{got:?}"
        );
        assert!(!got.iter().any(|g| matches!(g.0, 2 | 3 | 7)), "{got:?}");
        // The echo is a joined-line match (the documented limit of the line rule).
        assert!(got.iter().any(|g| g.0 == 8));
        // argv detection off drops the shapes the line rule cannot express.
        let off = scan_banned(&procs, None, false, &fleet);
        assert!(!off.iter().any(|x| x.pid == 4 || x.pid == 5));
        // Redaction: program and flag names only; scope is one derived word.
        let one = b.iter().find(|x| x.pid == 1).unwrap();
        assert_eq!(one.cmd, "python -m pytest -n");
        assert_eq!(one.scope, "paths");
        assert!(!one.cmd.contains("tests"));
        // Operator rules replace the built-ins.
        let custom = vec![Regex::new("cargo test").unwrap()];
        let cb = scan_banned(
            &[proc(9, None, &["cargo", "test", "--all"])],
            Some(&custom),
            true,
            &fleet,
        );
        assert_eq!(cb.len(), 1);
        assert_eq!(cb[0].cmd, "cargo --all");
        assert!(scan_banned(&procs, Some(&custom), true, &fleet).is_empty());
    }

    #[test]
    fn worker_count_reads_every_spelling() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(worker_count(&v("pytest -n 4")), Some(4));
        assert_eq!(worker_count(&v("pytest -n4")), Some(4));
        assert_eq!(worker_count(&v("pytest --numprocesses 3")), Some(3));
        assert_eq!(worker_count(&v("pytest --numprocesses=2")), Some(2));
        assert_eq!(worker_count(&v("pytest -n auto")), None);
        assert_eq!(worker_count(&v("pytest tests")), None);
    }

    #[test]
    fn banned_lines_render_with_counts() {
        let rep = Report {
            watched: 1,
            fired: vec![],
            init_timeouts: 0,
            watchdogs: 2,
            load: Some(1.234),
            banned: Some(vec![Banned {
                pid: 7,
                rule: "r".into(),
                scope: "suite",
                cwd: "fleet",
                cmd: "pytest -n".into(),
            }]),
        };
        let out = rep.render();
        assert!(out.contains("BANNED pid=7 rule=r scope=suite cwd=fleet cmd=pytest -n"));
        assert!(out.contains("watchdog 2 | load 1.23 | banned 1 | foreign 0"));
        assert_eq!(parse_sysctl_load("{ 2.50 1.00 0.50 }"), Some(2.5));
    }

    #[test]
    fn run_cycle_uses_derived_paths_and_persists_state() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        let cfgp = d.path().join("probe-config.json");
        std::fs::write(&cfgp, r#"{"sessions":["w1"]}"#).unwrap();
        std::fs::write(home.join("sessions/w1.jsonl"), a("PR: #1") + "\n").unwrap();
        let r = run_cycle_in(&cfgp, &home.join("sessions")).unwrap();
        assert_eq!(r.fired[0].tag, "PR");
        assert!(state_path(&cfgp).exists());
    }
}
