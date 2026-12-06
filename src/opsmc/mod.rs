//! Ops mission control: an autonomous ops first responder, ported headless from the KiroCrew
//! builtin app. Signals (alarms, pages, monitors) come from configured providers or an ingest
//! inbox; a heartbeat cycle claims what is firing, matches it against a compounding knowledge
//! ledger and hands an investigation brief to an agent. Read-only by default (`observe`): writes
//! to a provider need `act` mode AND a user rule that grants that exact action.
//!
//! Persisted contracts kept from the original (see docs/gap-analysis.json `ops-mission-control`):
//! the signal fingerprint, the content-addressed ledger id, the incident status grammar, bounded
//! suppression, and the fast-path bar. Dashboard, Slack mirroring, the keystone secret store and
//! git ledger sync are not ported; provider credentials stay with the provider commands.
pub mod cmd;
pub mod cycle;
pub mod ledger;
pub mod store;
pub mod tool;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Datelike, Timelike, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const APP_NAME: &str = "ops-mission-control";
const DIGEST_LEN: usize = 16;
pub const LEDGER_RECORD_V1: i64 = 1;

pub const STATE_FIRING: &str = "firing";
pub const STATE_OK: &str = "ok";
pub const STATE_UNKNOWN: &str = "unknown";
pub const STATE_SUPPRESSED: &str = "suppressed";

pub const MODE_OBSERVE: &str = "observe";
pub const MODE_PROPOSE: &str = "propose";
pub const MODE_ACT: &str = "act";

pub const ACTION_ACK: &str = "ack";
pub const ACTION_RESOLVE: &str = "resolve";
pub const ACTION_COMMENT: &str = "comment";
pub const ACTION_SILENCE: &str = "silence";
pub const VALID_ACTIONS: &[&str] = &[ACTION_ACK, ACTION_RESOLVE, ACTION_COMMENT, ACTION_SILENCE];
/// Actions that always carry a positive, bounded expiry.
pub const EXPIRING_ACTIONS: &[&str] = &[ACTION_SILENCE];
/// Actions whose effect is re-read from the provider afterwards.
pub const VERIFIABLE_ACTIONS: &[&str] = &[ACTION_RESOLVE, ACTION_SILENCE];

pub const VERIFY_PENDING: &str = "pending";
pub const VERIFY_CLEARED: &str = "cleared";
pub const VERIFY_STILL_FIRING: &str = "still_firing";
pub const VERIFY_UNKNOWN: &str = "unknown";
pub const VERIFY_NOT_CHECKABLE: &str = "not_checkable";

pub const DEFAULT_VERIFY_AFTER_SECS: i64 = 5 * 60;
pub const DEFAULT_SILENCE_SECS: i64 = 4 * 60 * 60;
pub const MAX_SILENCE_SECS: i64 = 24 * 60 * 60;

pub const CONFIDENCES: &[&str] = &["high", "medium", "low"];

/// Clamp a requested suppression window into `(0, MAX_SILENCE_SECS]`. Unparseable or
/// non-positive input yields the default, never "no expiry".
pub fn resolve_silence_secs(raw: Option<&Value>) -> i64 {
    let n = match raw {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match n {
        Some(n) if n > 0 => n.min(MAX_SILENCE_SECS),
        _ => DEFAULT_SILENCE_SECS,
    }
}

pub fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn parse_iso(s: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|n| n.and_utc())
}

pub fn iso_after(base: &str, secs: i64) -> String {
    let b = parse_iso(base).unwrap_or_else(Utc::now);
    (b + chrono::Duration::seconds(secs))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn sha16(basis: &str) -> String {
    let h = Sha256::digest(basis.as_bytes());
    hex::encode(h)[..DIGEST_LEN].to_string()
}

fn volatile() -> &'static [Regex] {
    static V: OnceLock<Vec<Regex>> = OnceLock::new();
    V.get_or_init(|| {
        [
            r"(?i)\d{4}-\d{2}-\d{2}[t ]\d{2}:\d{2}(:\d{2})?(\.\d+)?z?",
            r"\d{4}-\d{2}-\d{2}",
            r"\b\d{2}:\d{2}(:\d{2})?\b",
            r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
            r"(?i)\b[0-9a-f]{12,}\b",
            r"(?i)\b(i|vol|eni|snap|ami)-[0-9a-f]{8,}\b",
            r"\d+",
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap())
        .collect()
    })
}

/// Stable identity for *the kind of failure this is*: `sha256(source|shape)[:16]` where the shape
/// has timestamps, uuids, hex runs, instance-id suffixes and every bare number replaced. Changing
/// this invalidates every stored `LedgerEntry.fingerprints` entry.
pub fn compute_fingerprint(source: &str, resource: &str, title: &str) -> String {
    let mut shape = format!("{} {}", title, resource).trim().to_lowercase();
    for p in volatile() {
        shape = p.replace_all(&shape, "#").into_owned();
    }
    static NON: OnceLock<Regex> = OnceLock::new();
    let non = NON.get_or_init(|| Regex::new(r"[^a-z0-9#]+").unwrap());
    let shape = non.replace_all(&shape, " ").trim().to_string();
    sha16(&format!("{}|{}", source.trim().to_lowercase(), shape))
}

/// Content-addressed ledger id over (pattern, fix).
pub fn compute_entry_id(pattern: &str, fix: &str) -> String {
    sha16(&format!(
        "{}|{}",
        pattern.trim().to_lowercase(),
        fix.trim().to_lowercase()
    ))
}

/// Content hash of a proposal's exact terms: the thing an approval binds to.
pub fn proposal_digest(action: &str, sink: &str, note: &str, duration: Option<i64>) -> String {
    sha16(&format!(
        "{}|{}|{}|{}",
        action.trim().to_lowercase(),
        sink.trim().to_lowercase(),
        note.trim(),
        duration.map(|d| d.to_string()).unwrap_or_default()
    ))
}

pub fn normalize_severity(raw: &str) -> &'static str {
    let v = raw.trim().to_lowercase();
    match v.as_str() {
        "critical" => return "critical",
        "warning" => return "warning",
        "info" => return "info",
        _ => {}
    }
    static SEP: OnceLock<Regex> = OnceLock::new();
    let sep = SEP.get_or_init(|| Regex::new(r"[\s_.\-]+").unwrap());
    let v = sep.replace_all(&v, "");
    match v.as_ref() {
        "p1" | "sev1" | "high" | "error" | "alarm" | "urgent" | "fatal" => "critical",
        "p2" | "p3" | "sev2" | "warn" | "medium" | "degraded" => "warning",
        "p4" | "p5" | "sev3" | "low" | "ok" | "nominal" | "debug" => "info",
        // Unknown vocabulary is never allowed to manufacture top-priority work.
        _ => "warning",
    }
}

/// Provider state onto firing / ok / suppressed / unknown. Unknown stays unknown, never firing:
/// an unparseable state must not create phantom work.
pub fn normalize_state(raw: &str) -> &'static str {
    let v = raw.trim().to_lowercase();
    match v.as_str() {
        "firing" => STATE_FIRING,
        "ok" => STATE_OK,
        "unknown" => STATE_UNKNOWN,
        "suppressed" | "silenced" | "inhibited" | "muted" | "snoozed" | "downtime"
        | "in downtime" => STATE_SUPPRESSED,
        "alarm" | "alert" | "triggered" | "open" | "acknowledged" | "warn" | "active"
        | "unprocessed" => STATE_FIRING,
        "resolved" | "closed" | "cleared" | "nominal" => STATE_OK,
        _ => STATE_UNKNOWN,
    }
}

/// Tightest wins over observe < propose < act: a rule can only narrow the app default.
pub fn effective_mode(app_default: &str, rule_mode: Option<&str>) -> &'static str {
    fn rank(m: &str) -> usize {
        match m {
            MODE_ACT => 2,
            MODE_PROPOSE => 1,
            _ => 0,
        }
    }
    let level = match rule_mode {
        None => rank(app_default),
        Some(r) => rank(app_default).min(rank(r)),
    };
    [MODE_OBSERVE, MODE_PROPOSE, MODE_ACT][level]
}

// ------------------------------------------------------------------------------------ signal

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Signal {
    pub id: String,
    pub source: String,
    pub title: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub fired_at: String,
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub fingerprint: String,
    /// `<source>:<key>`: the identity the provider computed (exact-match key). Never derived.
    #[serde(default)]
    pub provider_key: String,
    #[serde(default)]
    pub suppressed_by: String,
    #[serde(default)]
    pub suppressed_reason: String,
}

impl Signal {
    /// Build a signal with severity/state normalised and the fingerprint computed. Adapters
    /// always go through this.
    pub fn create(source: &str, native_id: &str, title: &str) -> Self {
        Signal {
            id: format!("{source}:{native_id}"),
            source: source.into(),
            title: title.into(),
            severity: "warning".into(),
            state: STATE_FIRING.into(),
            fired_at: now_iso(),
            fingerprint: compute_fingerprint(source, "", title),
            ..Default::default()
        }
    }

    /// Normalise a free-form JSON object (the flat native envelope) into a signal.
    /// `source` defaults to `default_source`; `id` (or `native_id`) is required.
    pub fn from_native(v: &Value, default_source: &str) -> Result<Signal> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let source = {
            let x = s("source");
            if x.is_empty() {
                default_source.to_string()
            } else {
                x
            }
        };
        if source.is_empty() {
            return Err(anyhow!("signal needs a source"));
        }
        let native = {
            let x = s("native_id");
            if x.is_empty() {
                s("id")
            } else {
                x
            }
        };
        let native = native
            .strip_prefix(&format!("{source}:"))
            .unwrap_or(&native)
            .to_string();
        if native.is_empty() {
            return Err(anyhow!("signal needs an id"));
        }
        let title = s("title");
        if title.is_empty() {
            return Err(anyhow!("signal needs a title"));
        }
        let resource = s("resource");
        let pk = s("provider_key");
        // `state`/`status` is a scalar, or the Alertmanager v2 `gettableAlert` OBJECT
        // {"state": "suppressed", "silencedBy": [...], "inhibitedBy": [...]}.
        let st_val = v.get("state").or_else(|| v.get("status"));
        let status_obj = st_val.and_then(Value::as_object);
        let state_raw = match (st_val, status_obj) {
            (_, Some(o)) => o
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            (Some(Value::String(x)), _) => x.clone(),
            // No state at all: a signal handed to us is live work. An explicit unparseable state
            // stays `unknown` and is never claimed.
            (None, _) => STATE_FIRING.to_string(),
            _ => String::new(),
        };
        let list = |o: &serde_json::Map<String, Value>, k: &str| -> Vec<String> {
            o.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut suppressed_by = s("suppressed_by");
        let mut suppressed_reason = s("suppressed_reason");
        if let Some(o) = status_obj {
            let (sil, inh) = (list(o, "silencedBy"), list(o, "inhibitedBy"));
            if suppressed_by.is_empty() {
                suppressed_by = if !sil.is_empty() {
                    sil.join(",")
                } else {
                    inh.join(",")
                };
            }
            if suppressed_reason.is_empty() {
                if !sil.is_empty() {
                    suppressed_reason = "silenced".into();
                } else if !inh.is_empty() {
                    suppressed_reason = "inhibited".into();
                }
            }
        }
        let labels = v
            .get("labels")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            v.as_str()
                                .map(String::from)
                                .unwrap_or_else(|| v.to_string()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let fired = s("fired_at");
        Ok(Signal {
            id: format!("{source}:{native}"),
            source: source.clone(),
            title: title.clone(),
            severity: normalize_severity(&s("severity")).into(),
            state: normalize_state(&state_raw).into(),
            fired_at: if fired.is_empty() { now_iso() } else { fired },
            resource: resource.clone(),
            url: s("url"),
            labels,
            fingerprint: compute_fingerprint(&source, &resource, &title),
            provider_key: if pk.is_empty() {
                String::new()
            } else {
                format!("{source}:{pk}")
            },
            suppressed_by,
            suppressed_reason,
        })
    }
}

/// Parse a payload that is a single signal, `{"signals": [...]}`, a bare array, or an
/// Alertmanager webhook body (`{"alerts": [...]}` with `labels.alertname` and `fingerprint`).
pub fn parse_signals(text: &str, default_source: &str) -> Result<Vec<Signal>> {
    let v: Value = serde_json::from_str(text).map_err(|e| anyhow!("signals are not JSON: {e}"))?;
    let mut out = vec![];
    let items: Vec<Value> = match &v {
        Value::Array(a) => a.clone(),
        Value::Object(o) if o.contains_key("alerts") => {
            let alerts = o["alerts"].as_array().cloned().unwrap_or_default();
            alerts.iter().map(alertmanager_to_native).collect()
        }
        Value::Object(o) if o.contains_key("signals") => {
            o["signals"].as_array().cloned().unwrap_or_default()
        }
        Value::Object(_) => vec![v.clone()],
        _ => return Err(anyhow!("signals must be an object or an array")),
    };
    for it in &items {
        out.push(Signal::from_native(it, default_source)?);
    }
    Ok(out)
}

fn alertmanager_to_native(a: &Value) -> Value {
    let labels = a.get("labels").cloned().unwrap_or(Value::Null);
    let l = |k: &str| labels.get(k).and_then(Value::as_str).unwrap_or("");
    let fp = a.get("fingerprint").and_then(Value::as_str).unwrap_or("");
    let ann = a.get("annotations").cloned().unwrap_or(Value::Null);
    let title = {
        let t = l("alertname");
        let sum = ann.get("summary").and_then(Value::as_str).unwrap_or("");
        if !t.is_empty() {
            t.to_string()
        } else {
            sum.to_string()
        }
    };
    let resource = ["instance", "service", "job", "pod"]
        .iter()
        .map(|k| l(k))
        .find(|x| !x.is_empty())
        .unwrap_or("");
    let id = if fp.is_empty() {
        title.clone()
    } else {
        fp.to_string()
    };
    serde_json::json!({
        "source": "alertmanager",
        "id": id,
        "title": title,
        "severity": l("severity"),
        "status": a.get("status").cloned().unwrap_or(Value::Null),
        "resource": resource,
        "fired_at": a.get("startsAt").cloned().unwrap_or(Value::Null),
        "url": a.get("generatorURL").cloned().unwrap_or(Value::Null),
        "labels": labels,
        "provider_key": fp,
    })
}

// ------------------------------------------------------------------------------------ paths

#[derive(Debug, Clone)]
pub struct Ctx {
    pub root: PathBuf,
}

impl Ctx {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Ctx { root: root.into() }
    }
    pub fn default_location() -> Self {
        Ctx::new(crate::paths::home().join(APP_NAME))
    }
    pub fn ledger(&self) -> PathBuf {
        self.root.join("ledger.jsonl")
    }
    pub fn index(&self) -> PathBuf {
        self.root.join("dispatch_index.json")
    }
    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }
    pub fn inbox(&self) -> PathBuf {
        self.root.join("inbox.jsonl")
    }
    pub fn rotation(&self) -> PathBuf {
        self.root.join("rotation.json")
    }
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
}

// ---------------------------------------------------------------------------------- settings

/// A user act-rule: grants specific actions, on matching signals, up to a mode.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ActRule {
    pub id: String,
    /// Glob over `signal.source` (`*` wildcard). Empty matches any.
    #[serde(default)]
    pub source: String,
    /// Glob over `signal.title`. Empty matches any.
    #[serde(default)]
    pub title: String,
    /// Exact severity or empty.
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub actions: Vec<String>,
}

/// One signal provider: an argv that prints signals as JSON on stdout (no shell), optionally with
/// an action argv run for authorised writes (`DEV_TEAM_OPS_ACTION`, `_SIGNAL_ID`, `_NOTE`,
/// `_DURATION_SECS` in its environment). Credentials stay with those commands, never with the model.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Provider {
    pub name: String,
    #[serde(default)]
    pub poll_argv: Vec<String>,
    #[serde(default)]
    pub action_argv: Vec<String>,
    /// Optional read-only evidence gatherer for one signal (`DEV_TEAM_OPS_SIGNAL_ID`/`_TITLE`/
    /// `_RESOURCE` in its environment); its redacted, size-bounded stdout goes into the brief so
    /// the agent never needs provider credentials.
    #[serde(default)]
    pub evidence_argv: Vec<String>,
    /// Actions this provider's sink supports (silence is only claimed if the sink has a snooze).
    #[serde(default)]
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub operating_mode: String,
    pub max_claims_per_cycle: usize,
    pub stale_after_secs: i64,
    /// 0 = derive from `stale_after_secs` (x6).
    pub needs_human_stale_after_secs: i64,
    pub providers: Vec<Provider>,
    pub rules: Vec<ActRule>,
    /// Agent the cycle's `--run` flag investigates with.
    pub agent: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            operating_mode: MODE_OBSERVE.into(),
            max_claims_per_cycle: 3,
            stale_after_secs: 2 * 60 * 60,
            needs_human_stale_after_secs: 0,
            providers: vec![],
            rules: vec![],
            agent: crate::agents::DEFAULT_AGENT_NAME.into(),
        }
    }
}

pub const NEEDS_HUMAN_MULTIPLIER: i64 = 6;

impl Settings {
    pub fn load(ctx: &Ctx) -> Settings {
        std::fs::read_to_string(ctx.settings())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self, ctx: &Ctx) -> Result<()> {
        let _g = crate::store::FileLock::acquire(&ctx.settings())?;
        crate::store::atomic_write(
            &ctx.settings(),
            serde_json::to_string_pretty(self)?.as_bytes(),
        )
    }
    /// The needs-human window, RESOLVED (never the stored 0), and whether it was derived.
    pub fn sweep_windows(&self) -> (i64, i64, bool) {
        let derived = self.needs_human_stale_after_secs <= 0;
        let nh = if derived {
            self.stale_after_secs * NEEDS_HUMAN_MULTIPLIER
        } else {
            self.needs_human_stale_after_secs
        };
        (self.stale_after_secs, nh, derived)
    }
    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }
    /// First rule matching the signal, in order.
    pub fn matching_rule(&self, s: &Signal) -> Option<&ActRule> {
        self.rules.iter().find(|r| {
            glob_match(&r.source, &s.source)
                && glob_match(&r.title, &s.title)
                && (r.severity.is_empty() || r.severity == s.severity)
        })
    }
}

pub fn glob_match(pat: &str, text: &str) -> bool {
    if pat.is_empty() || pat == "*" {
        return true;
    }
    let (p, t) = (pat.to_lowercase(), text.to_lowercase());
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == t;
    }
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !t.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if i == parts.len() - 1 {
            return t.len() >= pos + part.len() && t[pos..].ends_with(part);
        } else {
            match t[pos..].find(part) {
                Some(ix) => pos += ix + part.len(),
                None => return false,
            }
        }
    }
    true
}

// ----------------------------------------------------------------------------------- rotation

/// On-call schedule: shifts by weekday and UTC hour window. An ABSENT file means no schedule
/// (always on shift); a FAULT (unreadable or unparseable) is off-shift, because a broken schedule
/// must not wake an unattended responder.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Shift {
    pub who: String,
    /// 0 = Monday .. 6 = Sunday; empty = every day.
    #[serde(default)]
    pub days: Vec<u32>,
    /// UTC hours, [start, end). start > end wraps midnight. Both 0 = all day.
    #[serde(default)]
    pub start_hour: u32,
    #[serde(default)]
    pub end_hour: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OnShift {
    /// No schedule file: nothing to gate on.
    NoSchedule,
    Yes(Vec<String>),
    No,
    /// Unreadable/unparseable: off shift.
    Fault(String),
}

impl OnShift {
    pub fn allows_work(&self) -> bool {
        matches!(self, OnShift::NoSchedule | OnShift::Yes(_))
    }
}

pub fn on_shift(path: &Path, now: DateTime<Utc>) -> OnShift {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return OnShift::NoSchedule,
        Err(e) => return OnShift::Fault(e.to_string()),
    };
    let doc: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return OnShift::Fault(e.to_string()),
    };
    let shifts: Vec<Shift> = match doc.get("shifts").cloned().map(serde_json::from_value) {
        Some(Ok(s)) => s,
        Some(Err(e)) => return OnShift::Fault(e.to_string()),
        None => return OnShift::Fault("no `shifts` array".into()),
    };
    let dow = now.weekday().num_days_from_monday();
    let hour = now.hour();
    let who: Vec<String> = shifts
        .iter()
        .filter(|s| {
            (s.days.is_empty() || s.days.contains(&dow))
                && if s.start_hour == s.end_hour {
                    true
                } else if s.start_hour < s.end_hour {
                    hour >= s.start_hour && hour < s.end_hour
                } else {
                    hour >= s.start_hour || hour < s.end_hour
                }
        })
        .map(|s| s.who.clone())
        .collect();
    if who.is_empty() {
        OnShift::No
    } else {
        OnShift::Yes(who)
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_ignores_volatile_parts_but_merges_numbers() {
        let a = compute_fingerprint(
            "cloudwatch",
            "i-0123456789abcdef0",
            "DLQ depth 500 at 2024-01-02T03:04:05Z",
        );
        let b = compute_fingerprint(
            "cloudwatch",
            "i-fedcba9876543210f",
            "DLQ depth 900 at 2025-06-07T08:09:10Z",
        );
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        let c = compute_fingerprint("datadog", "i-0123456789abcdef0", "DLQ depth 500");
        assert_ne!(a, c, "source is part of the identity");
    }

    #[test]
    fn fingerprint_over_merges_known_pairs() {
        // Documented behaviour: stripping every bare number collides these.
        assert_eq!(
            compute_fingerprint("x", "", "4xx error rate above 5"),
            compute_fingerprint("x", "", "5xx error rate above 1")
        );
        assert_eq!(
            compute_fingerprint("x", "", "p99 latency above 500ms"),
            compute_fingerprint("x", "", "p50 latency above 100ms")
        );
    }

    #[test]
    fn entry_id_is_content_addressed_and_case_insensitive() {
        assert_eq!(
            compute_entry_id(" Disk Full ", "Rotate logs"),
            compute_entry_id("disk full", "rotate logs")
        );
        assert_ne!(compute_entry_id("a", "b"), compute_entry_id("a", "c"));
    }

    #[test]
    fn state_and_severity_vocabularies() {
        for w in [
            "suppressed",
            "silenced",
            "Inhibited",
            "muted",
            "snoozed",
            "downtime",
            "in downtime",
        ] {
            assert_eq!(normalize_state(w), STATE_SUPPRESSED, "{w}");
        }
        for w in [
            "alarm",
            "triggered",
            "acknowledged",
            "active",
            "unprocessed",
        ] {
            assert_eq!(normalize_state(w), STATE_FIRING, "{w}");
        }
        for w in ["ok", "resolved", "closed", "nominal"] {
            assert_eq!(normalize_state(w), STATE_OK, "{w}");
        }
        assert_eq!(normalize_state("banana"), STATE_UNKNOWN);
        assert_eq!(normalize_severity("SEV_1"), "critical");
        assert_eq!(normalize_severity("sev 2"), "warning");
        assert_eq!(normalize_severity("P4"), "info");
        assert_eq!(normalize_severity("weird"), "warning");
    }

    #[test]
    fn silence_is_always_bounded() {
        assert_eq!(resolve_silence_secs(None), DEFAULT_SILENCE_SECS);
        assert_eq!(
            resolve_silence_secs(Some(&Value::from(-5))),
            DEFAULT_SILENCE_SECS
        );
        assert_eq!(
            resolve_silence_secs(Some(&Value::from(0))),
            DEFAULT_SILENCE_SECS
        );
        assert_eq!(
            resolve_silence_secs(Some(&Value::from("junk"))),
            DEFAULT_SILENCE_SECS
        );
        assert_eq!(resolve_silence_secs(Some(&Value::from(600))), 600);
        assert_eq!(resolve_silence_secs(Some(&Value::from("900"))), 900);
        assert_eq!(
            resolve_silence_secs(Some(&Value::from(10_000_000))),
            MAX_SILENCE_SECS
        );
    }

    #[test]
    fn mode_is_tightest_wins() {
        assert_eq!(effective_mode("act", Some("propose")), MODE_PROPOSE);
        assert_eq!(effective_mode("observe", Some("act")), MODE_OBSERVE);
        assert_eq!(effective_mode("act", None), MODE_ACT);
        assert_eq!(effective_mode("garbage", None), MODE_OBSERVE);
    }

    #[test]
    fn alertmanager_v2_suppressed_object_is_read() {
        let body = r#"{"alerts":[
          {"status":{"state":"suppressed","silencedBy":["abc"],"inhibitedBy":[]},"fingerprint":"f1",
           "labels":{"alertname":"HighLatency","severity":"critical","instance":"h1:9100"}},
          {"status":"firing","fingerprint":"f2","labels":{"alertname":"DiskFull"}},
          {"status":{"state":"active"},"fingerprint":"f3","labels":{"alertname":"Oom"}}]}"#;
        let s = parse_signals(body, "").unwrap();
        assert_eq!(s[0].state, STATE_SUPPRESSED);
        assert_eq!(s[0].suppressed_by, "abc");
        assert_eq!(s[0].suppressed_reason, "silenced");
        assert_eq!(s[0].provider_key, "alertmanager:f1");
        assert_eq!(s[0].severity, "critical");
        assert_eq!(s[1].state, STATE_FIRING);
        assert_eq!(
            s[2].state, STATE_FIRING,
            "v2 `active` is live work, not unknown"
        );
        assert_eq!(s[1].id, "alertmanager:f2");
    }

    #[test]
    fn native_signal_requires_id_title_source() {
        assert!(Signal::from_native(&serde_json::json!({"title":"t"}), "s").is_err());
        assert!(Signal::from_native(&serde_json::json!({"id":"1"}), "s").is_err());
        assert!(Signal::from_native(&serde_json::json!({"id":"1","title":"t"}), "").is_err());
        let s = Signal::from_native(
            &serde_json::json!({"id":"cw:1","source":"cw","title":"t","state":"ALARM"}),
            "",
        )
        .unwrap();
        assert_eq!(s.id, "cw:1");
        assert_eq!(s.state, STATE_FIRING);
    }

    #[test]
    fn rotation_absent_is_on_fault_is_off() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rotation.json");
        let now = chrono::DateTime::parse_from_rfc3339("2026-03-04T10:00:00Z")
            .unwrap()
            .to_utc(); // Wednesday
        assert_eq!(on_shift(&p, now), OnShift::NoSchedule);
        std::fs::write(&p, "{not json").unwrap();
        assert!(matches!(on_shift(&p, now), OnShift::Fault(_)));
        assert!(!on_shift(&p, now).allows_work());
        std::fs::write(
            &p,
            r#"{"shifts":[{"who":"ann","days":[2],"start_hour":9,"end_hour":17}]}"#,
        )
        .unwrap();
        assert_eq!(on_shift(&p, now), OnShift::Yes(vec!["ann".into()]));
        std::fs::write(
            &p,
            r#"{"shifts":[{"who":"ann","days":[0],"start_hour":9,"end_hour":17}]}"#,
        )
        .unwrap();
        assert_eq!(on_shift(&p, now), OnShift::No);
        // wraps midnight
        let late = chrono::DateTime::parse_from_rfc3339("2026-03-04T02:00:00Z")
            .unwrap()
            .to_utc();
        std::fs::write(
            &p,
            r#"{"shifts":[{"who":"bo","start_hour":22,"end_hour":6}]}"#,
        )
        .unwrap();
        assert_eq!(on_shift(&p, late), OnShift::Yes(vec!["bo".into()]));
        assert_eq!(on_shift(&p, now), OnShift::No);
    }

    #[test]
    fn globs_and_rules() {
        assert!(glob_match("cloud*", "CloudWatch"));
        assert!(glob_match("*dlq*", "my-dlq-depth"));
        assert!(glob_match("", "x"));
        assert!(!glob_match("a*b", "ac"));
        let mut st = Settings::default();
        st.rules.push(ActRule {
            id: "r".into(),
            source: "cloudwatch".into(),
            title: "*dlq*".into(),
            severity: String::new(),
            mode: "act".into(),
            actions: vec!["silence".into()],
        });
        let mut s = Signal::create("cloudwatch", "1", "Orders DLQ depth");
        s.severity = "warning".into();
        assert!(st.matching_rule(&s).is_some());
        s.source = "datadog".into();
        assert!(st.matching_rule(&s).is_none());
        let (w, nh, derived) = st.sweep_windows();
        assert_eq!((w, nh, derived), (7200, 43200, true));
    }
}
