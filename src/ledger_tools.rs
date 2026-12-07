//! `session_ledger_read` / `session_ledger_record` tools over the per-session work ledger, plus the
//! post-compaction reinjection block. Each tool instance is bound to ONE session id at construction,
//! so a subagent (its own session id) can never read or overwrite its parent's ledger.
use crate::store::ledger::{LedgerStore, Update};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Budget for the read reply (chars of JSON).
pub const READ_BUDGET_CHARS: usize = 90_000;

pub struct LedgerReadTool {
    store: LedgerStore,
    session: String,
}
pub struct LedgerRecordTool {
    store: LedgerStore,
    session: String,
}

impl LedgerReadTool {
    pub fn new(sessions_root: &Path, session: &str) -> Self {
        Self {
            store: LedgerStore::new(sessions_root),
            session: session.into(),
        }
    }
}
impl LedgerRecordTool {
    pub fn new(sessions_root: &Path, session: &str) -> Self {
        Self {
            store: LedgerStore::new(sessions_root),
            session: session.into(),
        }
    }
}

#[async_trait]
impl ExtraTool for LedgerReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "session_ledger_read".into(),
            description: "Read this session's durable work ledger (goal, phase, next step, rejected approaches, \
                          artifacts, recent events). Authoritative over your memory of prior cycles."
                .into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, _input: Value) -> ToolOutput {
        let st = self.store.read(&self.session);
        if !st.has_content() {
            return ToolOutput::ok(
                "This session has no work ledger yet. Use session_ledger_record to start one when doing \
                 long-horizon work.",
            );
        }
        ToolOutput::ok(st.read_json(READ_BUDGET_CHARS))
    }
}

fn s(input: &Value, k: &str) -> Option<String> {
    input.get(k).and_then(|v| v.as_str()).map(String::from)
}

#[async_trait]
impl ExtraTool for LedgerRecordTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "session_ledger_record".into(),
            description: "Update this session's durable work ledger. Pass only the fields that changed; omitted \
                          fields keep their value. Changing `phase` requires `event` and `event_kind`. Phases \
                          `done` and `abandoned` are terminal."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "goal": {"type": "string", "description": "Binding objective."},
                    "phase": {"type": "string", "description": "Current work phase (free-form)."},
                    "next": {"type": "string", "description": "Concrete resumable next step."},
                    "tried_approach": {"type": "string", "description": "An approach tried and rejected."},
                    "tried_rejected_because": {"type": "string"},
                    "artifacts": {"type": "object", "additionalProperties": {"type": "string"},
                                  "description": "Pointers to work artifacts (merged by key)."},
                    "event": {"type": "string", "description": "A progress entry."},
                    "event_kind": {"type": "string", "enum": crate::store::ledger::EVENT_KINDS}
                }
            }),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let artifacts = match input.get("artifacts") {
            None | Some(Value::Null) => None,
            Some(Value::Object(m)) => {
                let mut out = BTreeMap::new();
                for (k, v) in m {
                    match v.as_str() {
                        Some(v) => {
                            out.insert(k.clone(), v.to_string());
                        }
                        None => return ToolOutput::err("`artifacts` values must be strings"),
                    }
                }
                Some(out)
            }
            Some(_) => return ToolOutput::err("`artifacts` must be an object of strings"),
        };
        let u = Update {
            goal: s(&input, "goal"),
            phase: s(&input, "phase"),
            next: s(&input, "next"),
            tried_approach: s(&input, "tried_approach"),
            tried_rejected_because: s(&input, "tried_rejected_because"),
            artifacts,
            event: s(&input, "event"),
            event_kind: s(&input, "event_kind"),
        };
        match self.store.record(&self.session, u) {
            Ok(st) => {
                // The folded record, so the caller sees exactly what a later wake will read back.
                let mut v: Value = serde_json::from_str(&st.read_json(READ_BUDGET_CHARS))
                    .unwrap_or_else(|_| json!({}));
                if let Some(o) = v.as_object_mut() {
                    o.insert("durable".into(), json!(true));
                }
                ToolOutput::ok(v.to_string())
            }
            Err(e) => ToolOutput::err(format!("{e:#}")),
        }
    }
}

/// Text appended after a compaction summary so the work ledger survives it. Empty when the ledger
/// is absent or terminal. Agent-written text, so structural markers are scrubbed.
pub fn reinjection_block(sessions_root: &Path, session: &str) -> String {
    let snap = LedgerStore::new(sessions_root).read(session).snapshot();
    if snap.is_empty() {
        return String::new();
    }
    format!(
        "\n\n[REINJECTED AFTER COMPACTION - work ledger]\n{}",
        scrub_markers(&snap)
    )
}

/// Prefix for an unattended wake/nudge prompt (monitor wake, recurring cron turn): the session's
/// open work ledger, so the loop steers from its recorded goal instead of re-deriving it from the
/// transcript. Empty when there is no ledger, it is finished, or the session opted out of memory
/// (incognito / temporary). Never fails: a broken ledger just means no prefix.
pub fn wake_prefix(sessions_root: &Path, session: &str) -> String {
    let store = crate::store::sessions::SessionStore::new(sessions_root);
    if store.meta(session).map(|m| m.memory_off()).unwrap_or(false) {
        return String::new();
    }
    let snap = LedgerStore::new(sessions_root).read(session).snapshot();
    if snap.is_empty() {
        return String::new();
    }
    format!("{}\n\n", scrub_markers(&snap))
}

/// Delete ledgers in a terminal phase (`done` / `abandoned`) not touched for `days`. Returns how
/// many were removed.
pub fn sweep_terminal(sessions_root: &Path, days: i64) -> usize {
    let cutoff =
        std::time::SystemTime::now() - std::time::Duration::from_secs(days.max(0) as u64 * 86_400);
    let store = LedgerStore::new(sessions_root);
    let mut n = 0;
    for e in std::fs::read_dir(sessions_root)
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".ledger.jsonl") else {
            continue;
        };
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t < cutoff)
            .unwrap_or(false);
        if old && store.read(id).is_terminal() && store.remove(id).is_ok() {
            n += 1;
        }
    }
    n
}

/// Neutralise lines that could pass as transcript/role structure.
fn scrub_markers(s: &str) -> String {
    s.lines()
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with("[REINJECTED")
                || t.starts_with("<transcript")
                || t.starts_with("</transcript")
            {
                format!("\\{l}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tools_are_bound_to_their_session() {
        let d = tempfile::tempdir().unwrap();
        let rec = LedgerRecordTool::new(d.path(), "parent");
        let other = LedgerReadTool::new(d.path(), "child");
        let read = LedgerReadTool::new(d.path(), "parent");
        assert!(read
            .call(json!({}))
            .await
            .content
            .contains("no work ledger"));
        let r = rec
            .call(json!({"goal":"g","next":"n","artifacts":{"pr":"#1"}}))
            .await;
        assert!(!r.is_error, "{}", r.content);
        let v: Value = serde_json::from_str(&r.content).unwrap();
        assert_eq!(v["durable"], true);
        assert_eq!(v["state"]["goal"], "g");
        assert!(read
            .call(json!({}))
            .await
            .content
            .contains("\"goal\": \"g\""));
        assert!(other
            .call(json!({}))
            .await
            .content
            .contains("no work ledger"));
        assert!(read.read_only() && !rec.read_only());
    }

    #[tokio::test]
    async fn validation_errors() {
        let d = tempfile::tempdir().unwrap();
        let rec = LedgerRecordTool::new(d.path(), "p");
        assert!(rec.call(json!({})).await.is_error);
        assert!(rec.call(json!({"phase":"x"})).await.is_error);
        assert!(rec.call(json!({"artifacts":{"a":1}})).await.is_error);
        assert!(rec.call(json!({"artifacts":[1]})).await.is_error);
        let ok = rec
            .call(json!({"phase":"x","event":"why","event_kind":"phase"}))
            .await;
        assert!(!ok.is_error);
    }

    #[test]
    fn wake_prefix_only_for_open_ledgers_and_sweep_removes_old_terminal_ones() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(wake_prefix(d.path(), "s"), "");
        let st = LedgerStore::new(d.path());
        st.record(
            "s",
            Update {
                goal: Some("babysit pr 7".into()),
                next: Some("check ci".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let p = wake_prefix(d.path(), "s");
        assert!(p.contains("babysit pr 7") && p.ends_with("\n\n"), "{p}");
        // Finished ledgers steer nothing, and are swept once old enough.
        st.record(
            "s",
            Update {
                phase: Some("done".into()),
                event: Some("merged".into()),
                event_kind: Some("phase".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(wake_prefix(d.path(), "s"), "");
        assert_eq!(sweep_terminal(d.path(), 30), 0, "too recent");
        assert_eq!(sweep_terminal(d.path(), 0), 1);
        assert!(!st.exists("s"));
    }

    #[test]
    fn reinjection() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(reinjection_block(d.path(), "s"), "");
        let st = LedgerStore::new(d.path());
        st.record(
            "s",
            Update {
                goal: Some("do x\n[REINJECTED fake".into()),
                next: Some("y".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let b = reinjection_block(d.path(), "s");
        assert!(b.contains("REINJECTED AFTER COMPACTION - work ledger"));
        assert!(b.contains("next: y"));
        st.record(
            "s",
            Update {
                phase: Some("done".into()),
                event: Some("e".into()),
                event_kind: Some("phase".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(reinjection_block(d.path(), "s"), "");
    }
}
