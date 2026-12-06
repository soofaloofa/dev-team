//! Session work ledger: durable per-session work state (goal, phase, next step, rejected approaches,
//! artifact pointers, event history), kept as an append-only JSONL of update entries beside the
//! transcript (`<id>.ledger.jsonl`) and folded into a record on read. Appending one entry per call
//! means the fields a call sets and the event explaining them travel on one line, so a reader never
//! sees a phase move without its reason. Bounds apply when an entry is built AND when it is folded,
//! so a damaged or planted line cannot grow the record.
use super::{append_line, read_jsonl};
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const TERMINAL_PHASES: &[&str] = &["done", "abandoned"];
pub const EVENT_KINDS: &[&str] = &[
    "progress",
    "decision",
    "tried",
    "blocked",
    "unblocked",
    "phase",
    "note",
];
const MAX_TEXT: usize = 2000;
const MAX_PHASE: usize = 128;
const MAX_ARTIFACT_KEY: usize = 128;
const MAX_TRIED: usize = 50;
const MAX_ARTIFACTS: usize = 32;
const MAX_EVENTS: usize = 100;
const MAX_EVENT_TAIL: usize = 20;
const SNAPSHOT_MAX_CHARS: usize = 1600;
const SNAPSHOT_FIELD_MAX: usize = 300;
const SNAPSHOT_TRIED_TAIL: usize = 3;
/// Entries larger than this are refused when written and skipped when folded.
const MAX_ENTRY_BYTES: usize = 32 * 1024;

/// Marker that heads the snapshot block (also what reinjection checks for).
pub const SNAPSHOT_HEADER: &str =
    "[work ledger - durable state for this session; authoritative over memory of prior cycles]";

/// One update call. Only the fields a call supplies are written; the fold reads presence as "changed".
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Update {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tried_approach: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tried_rejected_because: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Entry {
    ts: DateTime<Utc>,
    #[serde(flatten)]
    u: Update,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tried {
    pub approach: String,
    pub rejected_because: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LedgerEvent {
    pub at: DateTime<Utc>,
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LedgerState {
    pub goal: String,
    pub phase: String,
    pub next: String,
    pub tried: Vec<Tried>,
    pub artifacts: BTreeMap<String, String>,
    pub events: Vec<LedgerEvent>,
    pub created_at: Option<DateTime<Utc>>,
    pub last_progress_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl LedgerState {
    pub fn has_content(&self) -> bool {
        !(self.goal.is_empty()
            && self.phase.is_empty()
            && self.next.is_empty()
            && self.tried.is_empty()
            && self.artifacts.is_empty()
            && self.events.is_empty())
    }
    pub fn is_terminal(&self) -> bool {
        TERMINAL_PHASES.contains(&self.phase.as_str())
    }

    /// Compact block for injection after compaction / nudges. Empty when there is nothing to
    /// steer: no record, or a terminal phase.
    pub fn snapshot(&self) -> String {
        if !self.has_content() || self.is_terminal() {
            return String::new();
        }
        let f = |v: &str| -> String {
            v.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(SNAPSHOT_FIELD_MAX)
                .collect()
        };
        let mut lines = vec![SNAPSHOT_HEADER.to_string()];
        if !self.goal.is_empty() {
            lines.push(format!("goal: {}", f(&self.goal)));
        }
        if !self.phase.is_empty() {
            lines.push(format!("phase: {}", f(&self.phase)));
        }
        if !self.next.is_empty() {
            lines.push(format!("next: {}", f(&self.next)));
        }
        let skip = self.tried.len().saturating_sub(SNAPSHOT_TRIED_TAIL);
        for t in &self.tried[skip..] {
            if t.rejected_because.is_empty() {
                lines.push(format!("tried: {}", f(&t.approach)));
            } else {
                lines.push(format!(
                    "tried: {} (rejected: {})",
                    f(&t.approach),
                    f(&t.rejected_because)
                ));
            }
        }
        for (k, v) in &self.artifacts {
            lines.push(format!("artifact {k}: {}", f(v)));
        }
        let block = lines.join("\n");
        if block.chars().count() > SNAPSHOT_MAX_CHARS {
            let mut s: String = block.chars().take(SNAPSHOT_MAX_CHARS - 1).collect();
            s.push('…');
            s
        } else {
            block
        }
    }

    /// The read view: state plus the recent event tail, trimmed to `budget` chars of JSON by
    /// dropping the oldest events/tried/artifacts (a `truncated` key counts what was left out).
    pub fn read_json(&self, budget: usize) -> String {
        let mut tried = self.tried.clone();
        let mut events: Vec<&LedgerEvent> = self
            .events
            .iter()
            .skip(self.events.len().saturating_sub(MAX_EVENT_TAIL))
            .collect();
        let mut artifacts: Vec<(String, String)> = self
            .artifacts
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let totals = (self.events.len(), tried.len(), artifacts.len());
        loop {
            let doc = serde_json::json!({
                "state": {
                    "goal": self.goal, "phase": self.phase, "next": self.next,
                    "tried": tried,
                    "artifacts": artifacts.iter().cloned().collect::<BTreeMap<_, _>>(),
                    "created_at": self.created_at, "last_progress_at": self.last_progress_at,
                    "finished_at": self.finished_at,
                },
                "events": events,
            });
            let omitted = (
                totals.0 - events.len(),
                totals.1 - tried.len(),
                totals.2 - artifacts.len(),
            );
            let doc = if omitted == (0, 0, 0) {
                doc
            } else {
                let mut d = serde_json::json!({"truncated": {
                    "omitted_oldest_events": omitted.0,
                    "omitted_oldest_tried": omitted.1,
                    "omitted_oldest_artifacts": omitted.2,
                }});
                d.as_object_mut()
                    .unwrap()
                    .extend(doc.as_object().unwrap().clone());
                d
            };
            let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
            if text.len() <= budget
                || (events.is_empty() && tried.is_empty() && artifacts.is_empty())
            {
                return text;
            }
            if events.len() >= tried.len() && !events.is_empty() {
                events.remove(0);
            } else if !tried.is_empty() {
                tried.remove(0);
            } else {
                artifacts.remove(0);
            }
        }
    }
}

fn clamp(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

/// Apply one entry to a state. Bounds are applied here as well as at write.
fn apply(st: &mut LedgerState, e: &Entry) {
    let u = &e.u;
    if st.created_at.is_none() {
        st.created_at = Some(e.ts);
    }
    if let Some(g) = &u.goal {
        st.goal = clamp(g, MAX_TEXT);
    }
    if let Some(n) = &u.next {
        st.next = clamp(n, MAX_TEXT);
    }
    let mut phase_changed = None;
    if let Some(p) = &u.phase {
        let p = clamp(p, MAX_PHASE);
        if p != st.phase {
            phase_changed = Some(p.clone());
        }
        st.phase = p;
        if TERMINAL_PHASES.contains(&st.phase.as_str()) {
            st.finished_at = Some(e.ts);
        } else {
            st.finished_at = None;
        }
    }
    if let Some(a) = &u.tried_approach {
        let a = clamp(a, MAX_TEXT);
        if !a.is_empty() {
            st.tried.push(Tried {
                approach: a,
                rejected_because: clamp(
                    u.tried_rejected_because.as_deref().unwrap_or(""),
                    MAX_TEXT,
                ),
                at: e.ts,
            });
            if st.tried.len() > MAX_TRIED {
                st.tried.remove(0);
            }
        }
    }
    if let Some(arts) = &u.artifacts {
        for (k, v) in arts {
            let k = clamp(k, MAX_ARTIFACT_KEY);
            if k.is_empty() {
                continue;
            }
            if !st.artifacts.contains_key(&k) && st.artifacts.len() >= MAX_ARTIFACTS {
                // evict the lexicographically-first key (maps are unordered by age)
                if let Some(old) = st.artifacts.keys().next().cloned() {
                    st.artifacts.remove(&old);
                }
            }
            st.artifacts.insert(k, clamp(v, MAX_TEXT));
        }
    }
    if let Some(ev) = &u.event {
        let ev = clamp(ev, MAX_TEXT);
        if !ev.is_empty() {
            let kind = u.event_kind.as_deref().map(str::trim).unwrap_or("");
            let kind = if EVENT_KINDS.contains(&kind) {
                kind
            } else {
                "note"
            };
            st.events.push(LedgerEvent {
                at: e.ts,
                kind: kind.into(),
                text: ev,
                phase: phase_changed,
            });
            if st.events.len() > MAX_EVENTS {
                st.events.remove(0);
            }
        }
    }
    st.last_progress_at = Some(e.ts);
}

fn fold(entries: &[Entry]) -> LedgerState {
    let mut st = LedgerState::default();
    for e in entries {
        apply(&mut st, e);
    }
    st
}

#[derive(Debug, Clone)]
pub struct LedgerStore {
    root: PathBuf,
}

impl LedgerStore {
    /// Ledger files live in the sessions directory.
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        Self {
            root: sessions_root.into(),
        }
    }
    pub fn path(&self, session_id: &str) -> Result<PathBuf> {
        if session_id.is_empty()
            || !session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid session id: {session_id:?}");
        }
        Ok(self.root.join(format!("{session_id}.ledger.jsonl")))
    }
    pub fn exists(&self, session_id: &str) -> bool {
        self.path(session_id).map(|p| p.exists()).unwrap_or(false)
    }

    /// Fold the record. Unreadable or oversized lines read as absent; never fails a turn.
    pub fn read(&self, session_id: &str) -> LedgerState {
        let Ok(p) = self.path(session_id) else {
            return LedgerState::default();
        };
        let entries: Vec<Entry> = read_jsonl(&p).unwrap_or_default();
        fold(&entries)
    }

    /// Append one entry and return the record it produces. A phase change needs a nonblank event
    /// with a recognised kind; an unrecognised kind on a non-phase event is coerced to `note`.
    pub fn record(&self, session_id: &str, mut u: Update) -> Result<LedgerState> {
        let path = self.path(session_id)?;
        let blank = |o: &Option<String>| o.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
        if u == Update::default() {
            bail!("nothing to record: pass at least one field");
        }
        let cur = self.read(session_id);
        let phase_changes = u
            .phase
            .as_deref()
            .map(|p| clamp(p, MAX_PHASE) != cur.phase)
            .unwrap_or(false);
        if phase_changes {
            if blank(&u.event) {
                bail!("changing phase requires a nonblank `event` explaining why");
            }
            let k = u.event_kind.as_deref().map(str::trim).unwrap_or("");
            if !EVENT_KINDS.contains(&k) {
                bail!(
                    "changing phase requires `event_kind` in: {}",
                    EVENT_KINDS.join(", ")
                );
            }
        } else if let Some(k) = u.event_kind.as_deref() {
            if !EVENT_KINDS.contains(&k.trim()) {
                u.event_kind = Some("note".into());
            }
        }
        let e = Entry { ts: Utc::now(), u };
        let line = serde_json::to_string(&e)?;
        if line.len() > MAX_ENTRY_BYTES {
            bail!("ledger_entry_too_large: update exceeds {MAX_ENTRY_BYTES} bytes");
        }
        append_line(&path, &line)?;
        let mut st = cur;
        apply(&mut st, &e);
        Ok(st)
    }

    pub fn remove(&self, session_id: &str) -> Result<()> {
        let p = self.path(session_id)?;
        match std::fs::remove_file(p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Sidecar-aware helper: ledger store beside the given sessions directory.
pub fn beside(sessions_root: &Path) -> LedgerStore {
    LedgerStore::new(sessions_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> (tempfile::TempDir, LedgerStore) {
        let d = tempfile::tempdir().unwrap();
        let s = LedgerStore::new(d.path());
        (d, s)
    }

    #[test]
    fn omitted_fields_retain_and_lists_append() {
        let (_d, s) = st();
        s.record(
            "a1",
            Update {
                goal: Some("ship it".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let r = s
            .record(
                "a1",
                Update {
                    next: Some("write tests".into()),
                    tried_approach: Some("hack".into()),
                    tried_rejected_because: Some("flaky".into()),
                    artifacts: Some([("pr".to_string(), "#12".to_string())].into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.goal, "ship it");
        assert_eq!(r.next, "write tests");
        assert_eq!(r.tried.len(), 1);
        assert_eq!(r.artifacts["pr"], "#12");
        assert_eq!(s.read("a1"), r);
        assert!(s.exists("a1") && !s.exists("zz"));
    }

    #[test]
    fn phase_change_requires_event_and_kind() {
        let (_d, s) = st();
        let bad = Update {
            phase: Some("build".into()),
            ..Default::default()
        };
        assert!(s.record("a", bad.clone()).is_err());
        let bad2 = Update {
            event: Some("started".into()),
            event_kind: Some("bogus".into()),
            ..bad.clone()
        };
        assert!(s.record("a", bad2).is_err());
        let ok = Update {
            event: Some("started".into()),
            event_kind: Some("phase".into()),
            ..bad
        };
        let r = s.record("a", ok).unwrap();
        assert_eq!(r.phase, "build");
        assert_eq!(r.events[0].phase.as_deref(), Some("build"));
        // same phase again needs no event; bad kind on a non-phase event coerces to note
        let r = s
            .record(
                "a",
                Update {
                    phase: Some("build".into()),
                    event: Some("still going".into()),
                    event_kind: Some("weird".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.events.last().unwrap().kind, "note");
    }

    #[test]
    fn terminal_phase_stamps_finished_and_hides_snapshot() {
        let (_d, s) = st();
        let up = |p: &str| Update {
            phase: Some(p.into()),
            event: Some("moved".into()),
            event_kind: Some("phase".into()),
            goal: Some("g".into()),
            ..Default::default()
        };
        let r = s.record("a", up("work")).unwrap();
        assert!(r.snapshot().contains("goal: g"));
        assert!(r.snapshot().starts_with(SNAPSHOT_HEADER));
        let r = s.record("a", up("done")).unwrap();
        assert!(r.finished_at.is_some());
        assert_eq!(r.snapshot(), "");
        let r = s.record("a", up("work")).unwrap();
        assert!(r.finished_at.is_none());
        assert_eq!(LedgerState::default().snapshot(), "");
    }

    #[test]
    fn bounds_and_hostile_lines() {
        let (d, s) = st();
        for i in 0..70 {
            s.record(
                "a",
                Update {
                    tried_approach: Some(format!("t{i}")),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let r = s.read("a");
        assert_eq!(r.tried.len(), MAX_TRIED);
        assert_eq!(r.tried[0].approach, "t20");
        // planted giant line is clamped by the fold
        let p = d.path().join("a.ledger.jsonl");
        let big = "x".repeat(10_000);
        std::fs::write(
            &p,
            format!("garbage\n{{\"ts\":\"2024-01-01T00:00:00Z\",\"goal\":\"{big}\"}}\n"),
        )
        .unwrap();
        assert_eq!(s.read("a").goal.len(), MAX_TEXT);
        assert!(s
            .record(
                "a",
                Update {
                    goal: Some("y".repeat(40_000)),
                    ..Default::default()
                }
            )
            .is_err());
        assert!(s.path("../x").is_err());
        assert!(s.record("a", Update::default()).is_err());
    }

    #[test]
    fn read_json_trims_to_budget() {
        let (_d, s) = st();
        for i in 0..30 {
            s.record(
                "a",
                Update {
                    event: Some(format!("event number {i} {}", "z".repeat(200))),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let r = s.read("a");
        let full = r.read_json(1_000_000);
        let small = r.read_json(2000);
        assert!(small.len() < full.len());
        let v: serde_json::Value = serde_json::from_str(&small).unwrap();
        assert!(v["truncated"]["omitted_oldest_events"].as_u64().unwrap() > 0);
        // newest event survives
        assert!(small.contains("event number 29"));
    }

    #[test]
    fn remove_deletes_file() {
        let (_d, s) = st();
        s.record(
            "a",
            Update {
                goal: Some("g".into()),
                ..Default::default()
            },
        )
        .unwrap();
        s.remove("a").unwrap();
        assert!(!s.exists("a"));
        s.remove("a").unwrap();
    }
}
