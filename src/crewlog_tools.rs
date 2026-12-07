//! Agent-facing, read-only views of the crew log: `crew_log_list`, `crew_log_read` and
//! `crew_log_resolve_ref`. The record is authority and the context is a cache, so a conductor or
//! worker re-reads its durable record after compaction instead of trusting memory.
//!
//! Scope: a caller may read its OWN session unit, the session units of everything it created
//! (descendants by `created_by`/`parent` lineage), and, when it is a crew member, its own crew's
//! member and crew units. Any other unit is refused. Output passes through the redactor.
use crate::engine::Engine;
use crate::store::crewlog::{CrewLog, Entry, EntryRef, Kind, Status};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

const MAX_LIMIT: usize = 200;
const DEFAULT_LIMIT: usize = 50;
const MAX_OUT_CHARS: usize = 60_000;

#[derive(Clone)]
pub struct Scope {
    root: PathBuf,
    sessions_root: PathBuf,
    session: String,
}

impl Scope {
    pub fn new(root: PathBuf, sessions_root: PathBuf, session: &str) -> Self {
        Self {
            root,
            sessions_root,
            session: session.into(),
        }
    }

    /// Every `(kind, id)` this caller may read.
    pub fn allowed(&self) -> BTreeSet<(&'static str, String)> {
        let mut s: BTreeSet<(&'static str, String)> = BTreeSet::new();
        s.insert(("session", self.session.clone()));
        let store = crate::store::sessions::SessionStore::new(&self.sessions_root);
        for (_, m) in crate::crews::worker_tree(&store, &self.session) {
            s.insert(("session", m.id));
        }
        if let Some(c) =
            crate::crews::session_binding(&self.sessions_root, &self.session).and_then(|b| b.crew)
        {
            s.insert(("member", c.clone()));
            s.insert(("crew", c));
        }
        s
    }

    fn check(&self, kind: Kind, id: &str) -> Result<(), String> {
        let k = kind.header_type();
        if self.allowed().iter().any(|(ak, ai)| *ak == k && ai == id) {
            Ok(())
        } else {
            Err(format!(
                "denied: {k} `{id}` is not your own session, a session you created, or your crew's log"
            ))
        }
    }
}

pub fn tools(engine: &Engine, session_id: &str) -> Vec<Arc<dyn ExtraTool>> {
    tools_in(Scope::new(
        crate::store::crewlog::default_root(),
        engine.sessions().root().to_path_buf(),
        session_id,
    ))
}

pub fn tools_in(scope: Scope) -> Vec<Arc<dyn ExtraTool>> {
    ["crew_log_list", "crew_log_read", "crew_log_resolve_ref"]
        .iter()
        .map(|n| {
            Arc::new(LogTool {
                scope: scope.clone(),
                name: n,
            }) as Arc<dyn ExtraTool>
        })
        .collect()
}

struct LogTool {
    scope: Scope,
    name: &'static str,
}

fn entry_json(e: &Entry) -> Value {
    e.to_value()
}

fn finish(v: Value) -> ToolOutput {
    let mut t = crate::redact::redact(&serde_json::to_string_pretty(&v).unwrap_or_default());
    if t.chars().count() > MAX_OUT_CHARS {
        t = t.chars().take(MAX_OUT_CHARS).collect::<String>()
            + "\n... [output cut; read with a smaller limit or a later from_seq]";
    }
    ToolOutput::ok(t)
}

#[async_trait]
impl ExtraTool for LogTool {
    fn spec(&self) -> ToolSpec {
        let (d, s) = match self.name {
            "crew_log_list" => (
                "List the crew-log units you may read: your own session, the sessions you created and your crew's units.",
                json!({"type":"object","properties":{}}),
            ),
            "crew_log_read" => (
                "Read entries from a crew-log unit you may read (default: your own session). The log is the durable record: \
                 re-read it after compaction rather than trusting memory. Page with `from_seq` (exclusive) and `limit`; \
                 `type` filters by entry type or `domain/` prefix.",
                json!({"type":"object","properties":{
                    "unit":{"type":"string","enum":["session","member","crew"]},
                    "id":{"type":"string","description":"unit id (default: your own session)"},
                    "from_seq":{"type":"integer","minimum":0},
                    "limit":{"type":"integer","minimum":1,"maximum":MAX_LIMIT},
                    "type":{"type":"string"}}}),
            ),
            _ => (
                "Resolve an entry `ref` ({unit, id, from, to?}) to the entries it cites, if you may read that unit.",
                json!({"type":"object","required":["unit","id","from"],"properties":{
                    "unit":{"type":"string"},"id":{"type":"string"},
                    "from":{"type":"integer","minimum":0},"to":{"type":"integer","minimum":0}}}),
            ),
        };
        ToolSpec {
            name: self.name.into(),
            description: d.into(),
            input_schema: s,
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let sc = self.scope.clone();
        let name = self.name;
        let r = tokio::task::spawn_blocking(move || run(&sc, name, &input)).await;
        match r {
            Ok(Ok(v)) => finish(v),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

fn run(sc: &Scope, name: &str, input: &Value) -> Result<Value, String> {
    let s = |k: &str| {
        input
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    match name {
        "crew_log_list" => {
            let mut rows = vec![];
            for (k, id) in sc.allowed() {
                let kind = Kind::parse(k).ok_or("bad kind")?;
                if CrewLog::exists(&sc.root, kind, &id) {
                    let tail = CrewLog::open(&sc.root, kind, &id)
                        .and_then(|l| l.tail_seq())
                        .unwrap_or(0);
                    rows.push(json!({"unit": k, "id": id, "tail_seq": tail}));
                }
            }
            Ok(json!({"units": rows}))
        }
        "crew_log_read" => {
            let kind = match s("unit") {
                Some(u) => Kind::parse(u).ok_or_else(|| format!("unknown unit kind `{u}`"))?,
                None => Kind::Session,
            };
            let id = s("id").unwrap_or(&sc.session).to_string();
            sc.check(kind, &id)?;
            let log = CrewLog::open(&sc.root, kind, &id).map_err(|e| e.to_string())?;
            let after = input.get("from_seq").and_then(Value::as_u64).unwrap_or(0);
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(DEFAULT_LIMIT)
                .clamp(1, MAX_LIMIT);
            let want = s("type");
            // Filter first, then page, so `next` stays a seq the caller can resume from.
            let (all, damaged) = log.read_all().map_err(|e| e.to_string())?;
            let tail = all.last().map(|e| e.seq).unwrap_or(0);
            let picked: Vec<&Entry> = all
                .iter()
                .filter(|e| e.seq > after)
                .filter(|e| {
                    want.is_none_or(|w| {
                        e.type_ == w || (w.ends_with('/') && e.type_.starts_with(w))
                    })
                })
                .collect();
            let page: Vec<Value> = picked.iter().take(limit).map(|e| entry_json(e)).collect();
            let next = (picked.len() > limit).then(|| picked[limit - 1].seq);
            Ok(
                json!({"unit": kind.header_type(), "id": id, "tail_seq": tail,
                      "entries": page, "next": next, "damaged_lines": damaged}),
            )
        }
        _ => {
            let (Some(unit), Some(id), Some(from)) = (
                s("unit"),
                s("id"),
                input.get("from").and_then(Value::as_u64),
            ) else {
                return Err("`unit`, `id` and `from` are required".into());
            };
            let kind = Kind::parse(unit).ok_or_else(|| format!("unknown unit kind `{unit}`"))?;
            sc.check(kind, id)?;
            let r = EntryRef {
                unit: unit.into(),
                id: id.into(),
                from,
                to: input.get("to").and_then(Value::as_u64),
            };
            let res = CrewLog::resolve(&sc.root, &r);
            let status = match res.status {
                Status::Ok => "ok",
                Status::Gone => "gone",
                Status::Corrupt => "corrupt",
                Status::Pruned => "pruned",
            };
            Ok(json!({"status": status,
                      "entries": res.entries.iter().map(entry_json).collect::<Vec<_>>()}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::crewlog::NewEntry;

    fn seed(root: &std::path::Path, kind: Kind, id: &str, n: usize) {
        let mut log = CrewLog::create(root, kind, id, Default::default()).unwrap();
        for i in 0..n {
            log.append(NewEntry::gateway(
                if i % 2 == 0 {
                    "turn/started"
                } else {
                    "message/received"
                },
                json!({"turn": i, "n": i, "note": "token AKIAIOSFODNN7EXAMPLE"}),
            ))
            .unwrap();
        }
    }

    #[tokio::test]
    async fn reads_own_and_descendants_only_with_redaction_and_paging() {
        let d = tempfile::tempdir().unwrap();
        let (root, sroot) = (d.path().join("log"), d.path().join("s"));
        std::fs::create_dir_all(&sroot).unwrap();
        let store = crate::store::sessions::SessionStore::new(&sroot);
        let me = store.create("a", "mock", d.path()).unwrap().id;
        let kid = store.create("a", "mock", d.path()).unwrap().id;
        let other = store.create("a", "mock", d.path()).unwrap().id;
        let c = me.clone();
        store.update_meta(&kid, |m| m.created_by = Some(c)).unwrap();
        for id in [&me, &kid, &other] {
            seed(&root, Kind::Session, id, 5);
        }
        let tools = tools_in(Scope::new(root, sroot, &me));
        let by = |n: &str| tools.iter().find(|t| t.spec().name == n).unwrap().clone();
        assert!(tools.iter().all(|t| t.read_only()));
        // Own log by default, redacted, paged by seq.
        let o = by("crew_log_read").call(json!({"limit": 2})).await;
        assert!(!o.is_error, "{}", o.content);
        assert!(!o.content.contains("AKIAIOSFODNN7EXAMPLE") && o.content.contains("REDACTED"));
        let v: Value = serde_json::from_str(&o.content).unwrap();
        assert_eq!(v["entries"].as_array().unwrap().len(), 2);
        let next = v["next"].as_u64().unwrap();
        let o2 = by("crew_log_read")
            .call(json!({"from_seq": next, "limit": 50}))
            .await;
        let v2: Value = serde_json::from_str(&o2.content).unwrap();
        assert_eq!(v2["entries"][0]["seq"].as_u64().unwrap(), next + 1);
        assert!(v2["next"].is_null());
        // Type filter.
        let o3 = by("crew_log_read").call(json!({"type": "message/"})).await;
        let v3: Value = serde_json::from_str(&o3.content).unwrap();
        assert!(v3["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["type"] == "message/received"));
        // A child it created is readable; a stranger is denied; bad kind errors.
        assert!(!by("crew_log_read").call(json!({"id": kid})).await.is_error);
        let denied = by("crew_log_read").call(json!({"id": other})).await;
        assert!(denied.is_error && denied.content.contains("denied"));
        assert!(
            by("crew_log_read")
                .call(json!({"unit": "crew", "id": "x"}))
                .await
                .is_error
        );
        assert!(
            by("crew_log_read")
                .call(json!({"unit": "bogus"}))
                .await
                .is_error
        );
        // list shows only readable units.
        let l = by("crew_log_list").call(json!({})).await;
        assert!(l.content.contains(&kid) && l.content.contains(&me) && !l.content.contains(&other));
        // resolve_ref honours the same scope.
        let r = by("crew_log_resolve_ref")
            .call(json!({"unit": "session", "id": me, "from": 1, "to": 2}))
            .await;
        let rv: Value = serde_json::from_str(&r.content).unwrap();
        assert_eq!(rv["status"], "ok");
        assert_eq!(rv["entries"].as_array().unwrap().len(), 2);
        let rd = by("crew_log_resolve_ref")
            .call(json!({"unit": "session", "id": other, "from": 1}))
            .await;
        assert!(rd.is_error);
    }
}
