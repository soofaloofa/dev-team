//! Recurring tool failures: a source of CANDIDATE lessons, never a writer of them.
//!
//! [`find_recurring`] groups failed `tool_invocation` rows of the security event log by
//! signature (tool kind + MCP tool name + rule id + normalized error) and reports a signature
//! as recurring when it spans two or more sessions or two or more UTC days. Nothing here writes
//! a lesson; `lessons failures --save N` is the only path from a finding to a lesson, and it
//! needs the person's say-so. The operation of a non-MCP row (a shell command line, which can
//! hold a secret) is never read.
use crate::store::sel::{SecurityEvent, Sel};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

pub const DEFAULT_WINDOW_DAYS: i64 = 7;
pub const DEFAULT_READ_LIMIT: usize = 20_000;
const CLIP: usize = 120;

const FAILED: &[&str] = &[
    "denied", "deny", "rejected", "blocked", "failed", "failure", "error", "timeout", "expired",
];

pub fn is_failure(outcome: &str) -> bool {
    let o = outcome.trim().to_lowercase();
    FAILED.contains(&o.as_str()) || o.starts_with("denied_") || o.starts_with("rejected_")
}

fn clip(s: &str) -> String {
    s.chars().take(CLIP).collect()
}

/// Collapse paths, long hex ids and numbers so one failure class has one signature.
pub fn normalize_error(e: &str) -> String {
    static RE: OnceLock<(Regex, Regex, Regex)> = OnceLock::new();
    let (path, hex, num) = RE.get_or_init(|| {
        (
            Regex::new(r"(?:[A-Za-z]:)?[~./\\][\w.\-]*[/\\][\w.\-/\\]*").unwrap(),
            Regex::new(r"\b[0-9a-fA-F]{8,}\b").unwrap(),
            Regex::new(r"\d+").unwrap(),
        )
    });
    let s = path.replace_all(e, "<path>");
    let s = hex.replace_all(&s, "<id>");
    let s = num.replace_all(&s, "<n>");
    clip(&s.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Recurrence {
    pub signature: String,
    pub tool_kind: String,
    pub tool_name: Option<String>,
    pub rule_id: Option<String>,
    pub error: String,
    pub count: usize,
    pub sessions: usize,
    pub days: usize,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// `new` | `growing` | `steady`, against the window before.
    pub trend: String,
}

struct Row {
    sig: String,
    kind: String,
    tool: Option<String>,
    rule: Option<String>,
    error: String,
    session: String,
    ts: DateTime<Utc>,
}

fn is_mcp(e: &SecurityEvent) -> bool {
    e.tool_kind == "mcp"
        || e.source == "mcp"
        || e.metadata
            .get("downstream_service")
            .is_some_and(|v| !v.is_null())
}

fn to_row(e: &SecurityEvent) -> Option<Row> {
    if e.event_type != "tool_invocation" || !is_failure(&e.outcome) {
        return None;
    }
    let ts = DateTime::parse_from_rfc3339(&e.timestamp)
        .ok()?
        .with_timezone(&Utc);
    let err = normalize_error(&e.error);
    // startup gating, not a tool failure
    if err.to_lowercase().contains("feature disabled") {
        return None;
    }
    let mcp = is_mcp(e);
    let tool = mcp.then(|| clip(&e.operation)).filter(|t| !t.is_empty());
    let rule = e
        .metadata
        .get("rule_id")
        .and_then(|v| v.as_str())
        .map(clip)
        .filter(|s| !s.is_empty());
    let kind = clip(if e.tool_kind.is_empty() {
        "unknown"
    } else {
        &e.tool_kind
    });
    let by_error_only = err.contains("turn_limit") || err.contains("child_escalation_limit");
    let sig = if by_error_only {
        format!("||| {err}")
    } else {
        format!(
            "{kind} | {} | {} | {err}",
            tool.as_deref().unwrap_or(""),
            rule.as_deref().unwrap_or("")
        )
    };
    let session = if !e.caller_identity.is_empty() {
        e.caller_identity.clone()
    } else {
        e.metadata
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    Some(Row {
        sig,
        kind,
        tool,
        rule,
        error: err,
        session,
        ts,
    })
}

/// Recurring failures within `[now - window, now]`, most frequent first.
pub fn find_recurring(
    events: &[SecurityEvent],
    now: DateTime<Utc>,
    window: Duration,
) -> Vec<Recurrence> {
    let cur_start = now - window;
    let prev_start = now - window - window;
    let mut cur: HashMap<String, Vec<Row>> = HashMap::new();
    let mut prev: HashMap<String, usize> = HashMap::new();
    for r in events.iter().filter_map(to_row) {
        if r.ts > now {
            continue;
        }
        if r.ts >= cur_start {
            cur.entry(r.sig.clone()).or_default().push(r);
        } else if r.ts >= prev_start {
            *prev.entry(r.sig.clone()).or_default() += 1;
        }
    }
    let mut out: Vec<Recurrence> = cur
        .into_iter()
        .filter_map(|(sig, rows)| {
            let sessions: BTreeSet<&str> = rows
                .iter()
                .map(|r| r.session.as_str())
                .filter(|s| !s.is_empty())
                .collect();
            let days: BTreeSet<_> = rows.iter().map(|r| r.ts.date_naive()).collect();
            if sessions.len() < 2 && days.len() < 2 {
                return None;
            }
            let before = prev.get(&sig).copied().unwrap_or(0);
            let trend = if before == 0 {
                "new"
            } else if rows.len() > before {
                "growing"
            } else {
                "steady"
            };
            let first = rows.iter().map(|r| r.ts).min()?;
            let last = rows.iter().map(|r| r.ts).max()?;
            let r0 = &rows[0];
            Some(Recurrence {
                signature: sig.clone(),
                tool_kind: r0.kind.clone(),
                tool_name: r0.tool.clone(),
                rule_id: r0.rule.clone(),
                error: r0.error.clone(),
                count: rows.len(),
                sessions: sessions.len(),
                days: days.len(),
                first_seen: first,
                last_seen: last,
                trend: trend.into(),
            })
        })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.signature.cmp(&b.signature)));
    out
}

pub fn scan(
    sel: &Sel,
    now: DateTime<Utc>,
    window_days: i64,
    read_limit: usize,
) -> Result<Vec<Recurrence>> {
    let evs = sel.recent(read_limit)?;
    Ok(find_recurring(
        &evs,
        now,
        Duration::days(window_days.max(1)),
    ))
}

/// A short imperative draft for the person to edit; it names the tool and the failure class,
/// never a command line.
pub fn draft_lesson(r: &Recurrence) -> String {
    let name = r.tool_name.clone().unwrap_or_else(|| {
        if r.tool_kind == "unknown" {
            "a tool".into()
        } else {
            format!("the {} tool", r.tool_kind)
        }
    });
    let err = if r.error.is_empty() {
        "it failed".to_string()
    } else {
        r.error.clone()
    };
    format!(
        "{name} keeps failing ({err}); check the preconditions or pick another approach before retrying."
    )
}

/// Record one failed tool call as a `tool_invocation` row (the input to [`find_recurring`]).
/// Best-effort; the error text is redacted by the log itself.
pub fn record_tool_failure(sel: &Sel, session_id: &str, tool: &str, kind: &str, error: &str) {
    let mut ev = SecurityEvent::new("tool_invocation", tool, "failed")
        .with_tool_kind(kind)
        .with_source(if kind == "mcp" { "mcp" } else { "engine" })
        .with_error(error)
        .with_metadata(json!({"session_id": session_id}));
    ev.caller_identity = session_id.to_string();
    if let Err(e) = sel.append(ev) {
        tracing::warn!("failure row not recorded: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(outcome: &str, err: &str, session: &str, at: DateTime<Utc>) -> SecurityEvent {
        let mut e = SecurityEvent::new("tool_invocation", "cat /home/me/secret.txt", outcome)
            .with_tool_kind("bash")
            .with_error(err);
        e.caller_identity = session.into();
        e.timestamp = at.to_rfc3339();
        e
    }

    #[test]
    fn normalizes() {
        assert_eq!(
            normalize_error("open /Users/x/a.txt failed: code 13 id deadbeefcafe1234"),
            "open <path> failed: code <n> id <id>"
        );
        assert_eq!(normalize_error("a   b\n c"), "a b c");
        assert!(normalize_error(&"x".repeat(500)).len() <= 120);
    }

    #[test]
    fn recurrence_needs_two_sessions_or_two_days() {
        let now = Utc::now();
        let h = Duration::hours(1);
        let evs = vec![
            // burst: one session, one day -> not recurring
            ev("failed", "no such file /a/1", "s1", now - h),
            ev("failed", "no such file /a/2", "s1", now - h * 2),
            // two sessions -> recurring (paths/numbers collapse to one signature)
            ev("denied", "blocked rule 7", "s1", now - h),
            ev("denied", "blocked rule 9", "s2", now - h),
            // success rows ignored
            ev("allow", "", "s3", now - h),
            // two days, no session identity -> counts by day only
            ev("timeout", "took 30s", "", now - h),
            ev("timeout", "took 45s", "", now - Duration::days(2)),
        ];
        let r = find_recurring(&evs, now, Duration::days(7));
        let sigs: Vec<&str> = r.iter().map(|x| x.error.as_str()).collect();
        assert_eq!(r.len(), 2, "{sigs:?}");
        let blocked = r
            .iter()
            .find(|x| x.error.starts_with("blocked rule"))
            .unwrap();
        assert_eq!((blocked.count, blocked.sessions), (2, 2));
        assert_eq!(blocked.trend, "new");
        let to = r.iter().find(|x| x.error.starts_with("took")).unwrap();
        assert_eq!((to.sessions, to.days), (0, 2));
        // the shell command line was never read into the signature
        assert!(r.iter().all(|x| !x.signature.contains("secret.txt")));
    }

    #[test]
    fn trend_and_mcp_names() {
        let now = Utc::now();
        let d = Duration::days(1);
        let mut v = vec![];
        for i in 0..3 {
            let mut e = ev("error", "boom", &format!("s{i}"), now - d);
            e.tool_kind = "mcp".into();
            e.operation = "gh_search".into();
            v.push(e);
        }
        let mut old = ev("error", "boom", "s9", now - d * 10);
        old.tool_kind = "mcp".into();
        old.operation = "gh_search".into();
        v.push(old);
        let r = find_recurring(&v, now, Duration::days(7));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].tool_name.as_deref(), Some("gh_search"));
        assert_eq!(r[0].trend, "growing");
        assert!(draft_lesson(&r[0]).contains("gh_search"));
        // feature-disabled gating is skipped
        let g = vec![
            ev("denied", "feature disabled", "a", now),
            ev("denied", "feature disabled", "b", now),
        ];
        assert!(find_recurring(&g, now, Duration::days(7)).is_empty());
    }

    #[test]
    fn records_and_scans_through_sel() {
        let d = tempfile::tempdir().unwrap();
        let sel = Sel::at(d.path());
        record_tool_failure(&sel, "sess-a", "bash", "bash", "exit 2: cargo not found");
        record_tool_failure(&sel, "sess-b", "bash", "bash", "exit 2: cargo not found");
        let r = scan(&sel, Utc::now(), 7, 1000).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].sessions, 2);
        assert!(is_failure("denied_policy") && !is_failure("ok"));
    }
}
