//! The conductor work ledger: a durable item table shared by a conductor session and the workers
//! it dispatched. Two parties write and neither owns it, so the writer-ownership rule is
//! structural: [`apply_conductor`] writes `title/acceptance/state/verdict/decision/worker/round/
//! fails/pending_wake_at`; [`apply_worker`] writes `status/reason/wake_at/summary/artifacts/pr`.
//! The worker-facing tools expose no conductor parameter, so a worker cannot reach a conductor
//! field by construction.
//!
//! Storage is an append-only event log per conductor session
//! (`<sessions>/<conductor>.work.jsonl`); the board is a fold of that log. Caps refuse rather than
//! truncate (a truncated summary the worker believes landed whole is an undetectable loss); the one
//! exception is a worker summary over [`SUMMARY_CAP`], which is clamped and says so in the reply.
use crate::engine::Engine;
use crate::store::{append_line, FileLock};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const TITLE_CAP: usize = 200;
pub const ACCEPTANCE_CAP: usize = 4_000;
pub const DECISION_CAP: usize = 2_000;
pub const SUMMARY_CAP: usize = 500;
pub const MAX_ITEMS: usize = 500;
pub const MAX_ARTIFACTS: usize = 20;
pub const WAKE_HORIZON_HOURS: i64 = 24;
pub const READ_BUDGET_CHARS: usize = 90_000;
pub const ITEM_STATES: &[&str] = &["open", "accepted", "rejected", "abandoned"];
pub const VERDICTS: &[&str] = &["pass", "fail", "pending", "refused", "error"];
pub const WORKER_STATUSES: &[&str] = &["progress", "done", "blocked", "question"];
pub const BLOCKED_REASONS: &[&str] = &["approval", "needs_human"];

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Worker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Item {
    pub item_id: String,
    pub title: String,
    pub acceptance: String,
    pub state: String,
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    pub fails: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_wake_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_session: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(flatten)]
    pub worker: Worker,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub at: String,
    pub actor: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Board {
    pub goal: Option<String>,
    pub round: u32,
    pub created_total: usize,
    pub items: BTreeMap<String, Item>,
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn cap(what: &str, v: &str, max: usize) -> Result<()> {
    if v.chars().count() > max {
        bail!(
            "{what} is {} chars, over the {max} cap (nothing was written)",
            v.chars().count()
        );
    }
    Ok(())
}

fn wake(v: &str) -> Result<String> {
    let t: DateTime<Utc> = DateTime::parse_from_rfc3339(v)
        .map_err(|_| anyhow::anyhow!("wake time `{v}` is not RFC 3339"))?
        .with_timezone(&Utc);
    if t > Utc::now() + Duration::hours(WAKE_HORIZON_HOURS) {
        bail!("wake time is more than {WAKE_HORIZON_HOURS}h away");
    }
    Ok(t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// The store: one log per conductor session.
#[derive(Clone)]
pub struct WorkLedger {
    sessions_root: PathBuf,
}

impl WorkLedger {
    pub fn new(sessions_root: &Path) -> Self {
        Self {
            sessions_root: sessions_root.to_path_buf(),
        }
    }

    pub fn path(&self, conductor: &str) -> Result<PathBuf> {
        if conductor.is_empty() || conductor.contains(['/', '\\']) || conductor.contains("..") {
            bail!("invalid conductor session id");
        }
        Ok(self.sessions_root.join(format!("{conductor}.work.jsonl")))
    }

    fn events(&self, conductor: &str) -> (Vec<Event>, usize) {
        let Ok(p) = self.path(conductor) else {
            return (vec![], 0);
        };
        let Ok(t) = std::fs::read_to_string(p) else {
            return (vec![], 0);
        };
        let mut bad = 0;
        let ev = t
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| match serde_json::from_str::<Event>(l) {
                Ok(e) => Some(e),
                Err(_) => {
                    bad += 1;
                    None
                }
            })
            .collect();
        (ev, bad)
    }

    pub fn fold(&self, conductor: &str) -> Board {
        fold(&self.events(conductor).0)
    }

    fn append(&self, conductor: &str, e: &Event) -> Result<()> {
        append_line(&self.path(conductor)?, &serde_json::to_string(e)?)
    }

    fn lock(&self, conductor: &str) -> Result<FileLock> {
        FileLock::acquire(&self.path(conductor)?.with_extension("state"))
    }

    /// Conductor-side write. Validates against the folded board, then appends one event.
    pub fn apply_conductor(&self, conductor: &str, args: &Value) -> Result<(String, Option<Item>)> {
        let _g = self.lock(conductor)?;
        let board = self.fold(conductor);
        let action = sv(args, "action").ok_or_else(|| anyhow::anyhow!("missing `action`"))?;
        let item_id = sv(args, "item_id");
        let item = |board: &Board| -> Result<Item> {
            let id = item_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("`item_id` is required for {action}"))?;
            board
                .items
                .get(&id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no item `{id}`"))
        };
        let mut data = json!({});
        let mut id_out = item_id.clone();
        match action.as_str() {
            "goal" => {
                let g = sv(args, "goal").ok_or_else(|| anyhow::anyhow!("`goal` is required"))?;
                cap("goal", &g, DECISION_CAP)?;
                data = json!({"goal": g});
            }
            "create" => {
                let title =
                    sv(args, "title").ok_or_else(|| anyhow::anyhow!("`title` is required"))?;
                let acc = sv(args, "acceptance")
                    .ok_or_else(|| anyhow::anyhow!("`acceptance` is required"))?;
                cap("title", &title, TITLE_CAP)?;
                cap("acceptance", &acc, ACCEPTANCE_CAP)?;
                if board.created_total >= MAX_ITEMS {
                    bail!("this ledger already created {MAX_ITEMS} items");
                }
                let id = format!("w{}", board.created_total + 1);
                data = json!({"title": title, "acceptance": acc});
                id_out = Some(id);
            }
            "bind" => {
                let it = item(&board)?;
                let w = sv(args, "worker_session")
                    .or_else(|| sv(args, "session"))
                    .ok_or_else(|| anyhow::anyhow!("`worker_session` is required"))?;
                if it.state != "open" {
                    bail!("item {} is {}", it.item_id, it.state);
                }
                if let Some(o) = board.items.values().find(|o| {
                    o.item_id != it.item_id
                        && o.state == "open"
                        && o.worker_session.as_deref() == Some(w.as_str())
                }) {
                    bail!("worker {w} already holds open item {}", o.item_id);
                }
                if let Ok(m) =
                    crate::store::sessions::SessionStore::new(&self.sessions_root).meta(&w)
                {
                    let mine = m.created_by.as_deref() == Some(conductor)
                        || m.parent.as_deref() == Some(conductor);
                    if !mine {
                        bail!("session {w} was not created by this conductor");
                    }
                } else {
                    bail!("no such session `{w}`");
                }
                data = json!({"worker_session": w});
            }
            "decide" => {
                let it = item(&board)?;
                let d = sv(args, "decision")
                    .ok_or_else(|| anyhow::anyhow!("`decision` is required"))?;
                cap("decision", &d, DECISION_CAP)?;
                if it.state != "open" {
                    bail!("item {} is {}", it.item_id, it.state);
                }
                data = json!({"decision": d});
            }
            "verdict" => {
                let _ = item(&board)?;
                let v = sv(args, "verdict").unwrap_or_default();
                if !VERDICTS.contains(&v.as_str()) {
                    bail!("verdict must be one of {}", VERDICTS.join("|"));
                }
                data = json!({"verdict": v, "fails": args.get("fails").and_then(|f| f.as_u64())});
            }
            "accept" => {
                let it = item(&board)?;
                if it.state != "open" {
                    bail!("item {} is {}", it.item_id, it.state);
                }
                if it.verdict.as_deref() == Some("fail") {
                    bail!(
                        "item {} has a failing verdict; record a pass verdict first",
                        it.item_id
                    );
                }
            }
            "close" => {
                let it = item(&board)?;
                if it.state != "open" {
                    bail!("item {} is already {}", it.item_id, it.state);
                }
                let st = sv(args, "state").unwrap_or_else(|| "abandoned".into());
                if !["rejected", "abandoned", "accepted"].contains(&st.as_str()) {
                    bail!("close state must be rejected|abandoned|accepted");
                }
                data = json!({"state": st});
                if let Some(v) = sv(args, "verdict") {
                    if !VERDICTS.contains(&v.as_str()) {
                        bail!("verdict must be one of {}", VERDICTS.join("|"));
                    }
                    // The verdict first, then the close it justifies.
                    self.append(
                        conductor,
                        &Event {
                            at: now(),
                            actor: "conductor".into(),
                            action: "verdict".into(),
                            item_id: id_out.clone(),
                            data: json!({"verdict": v, "fails": args.get("fails").and_then(|f| f.as_u64())}),
                        },
                    )?;
                }
            }
            "ask" => {
                let it = item(&board)?;
                let q = sv(args, "question")
                    .ok_or_else(|| anyhow::anyhow!("`question` is required"))?;
                cap("question", &q, DECISION_CAP)?;
                let opts: Vec<String> = args
                    .get("options")
                    .and_then(|o| o.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let pick = sv(args, "pick");
                if let Some(p) = &pick {
                    if !opts.contains(p) {
                        bail!("`pick` must be one of the option labels");
                    }
                }
                let _ = it;
                data = json!({"question": q, "options": opts, "pick": pick});
            }
            a => bail!("unknown action `{a}` (goal|create|bind|decide|verdict|accept|close|ask)"),
        }
        if let Some(w) = sv(args, "pending_wake_at") {
            data["pending_wake_at"] = json!(wake(&w)?);
        }
        let e = Event {
            at: now(),
            actor: "conductor".into(),
            action: action.clone(),
            item_id: id_out.clone(),
            data,
        };
        self.append(conductor, &e)?;
        let b = self.fold(conductor);
        let it = id_out.and_then(|i| b.items.get(&i).cloned());
        Ok((action, it))
    }

    /// The conductor an item-bound `worker` reports to, and its open item.
    pub fn find_binding(&self, worker: &str) -> Option<(String, Item)> {
        let store = crate::store::sessions::SessionStore::new(&self.sessions_root);
        let m = store.meta(worker).ok()?;
        let conductor = m.created_by.or(m.parent)?;
        let b = self.fold(&conductor);
        let it = b
            .items
            .values()
            .find(|i| i.state == "open" && i.worker_session.as_deref() == Some(worker))?
            .clone();
        Some((conductor, it))
    }

    /// Worker-side write: only the worker half, only on the item bound to `worker`.
    pub fn apply_worker(
        &self,
        worker: &str,
        args: &Value,
    ) -> Result<(Item, Option<(usize, usize)>)> {
        let (conductor, it) = self
            .find_binding(worker)
            .ok_or_else(|| anyhow::anyhow!("this session is not bound to an open work item"))?;
        let _g = self.lock(&conductor)?;
        let status = sv(args, "status").ok_or_else(|| anyhow::anyhow!("`status` is required"))?;
        if !WORKER_STATUSES.contains(&status.as_str()) {
            bail!("status must be one of {}", WORKER_STATUSES.join("|"));
        }
        let reason = sv(args, "reason");
        if let Some(r) = &reason {
            if !BLOCKED_REASONS.contains(&r.as_str()) {
                bail!("reason must be one of {}", BLOCKED_REASONS.join("|"));
            }
            if !matches!(status.as_str(), "blocked" | "question") {
                bail!("`reason` rides only on blocked or question reports");
            }
        }
        let summary = sv(args, "summary").unwrap_or_default();
        let mut clamped = None;
        let summary = if summary.chars().count() > SUMMARY_CAP {
            clamped = Some((summary.chars().count(), SUMMARY_CAP));
            format!(
                "{} [clipped from {} chars]",
                clip(&summary, SUMMARY_CAP),
                summary.chars().count()
            )
        } else {
            summary
        };
        let artifacts: Vec<String> = args
            .get("artifacts")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if artifacts.len() > MAX_ARTIFACTS {
            bail!("at most {MAX_ARTIFACTS} artifacts (nothing was written)");
        }
        let wake_at = match sv(args, "wake_at") {
            Some(w) => Some(wake(&w)?),
            None => None,
        };
        let e = Event {
            at: now(),
            actor: "worker".into(),
            action: "report".into(),
            item_id: Some(it.item_id.clone()),
            data: json!({"status": status, "reason": reason, "wake_at": wake_at, "summary": summary,
                         "artifacts": artifacts, "pr": sv(args, "pr"), "worker": worker}),
        };
        self.append(&conductor, &e)?;
        let b = self.fold(&conductor);
        Ok((b.items.get(&it.item_id).cloned().unwrap_or(it), clamped))
    }

    /// Compact the log: drop torn lines, keep every valid event. Returns (items, events, removed).
    pub fn rebuild(&self, conductor: &str) -> Result<(usize, usize, usize)> {
        let _g = self.lock(conductor)?;
        let (ev, bad) = self.events(conductor);
        if bad > 0 {
            let body: String = ev
                .iter()
                .map(|e| serde_json::to_string(e).unwrap_or_default() + "\n")
                .collect();
            crate::store::atomic_write(&self.path(conductor)?, body.as_bytes())?;
        }
        Ok((fold(&ev).items.len(), ev.len(), bad))
    }
}

fn sv(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn fold(events: &[Event]) -> Board {
    let mut b = Board::default();
    for e in events {
        let d = &e.data;
        let id = e.item_id.clone();
        let take = |k: &str| d.get(k).and_then(|x| x.as_str()).map(String::from);
        match e.action.as_str() {
            "goal" => {
                b.goal = take("goal");
                b.round += 1;
            }
            "create" => {
                if let Some(id) = id {
                    b.created_total += 1;
                    b.items.insert(
                        id.clone(),
                        Item {
                            item_id: id,
                            title: take("title").unwrap_or_default(),
                            acceptance: take("acceptance").unwrap_or_default(),
                            state: "open".into(),
                            round: 0,
                            decision: None,
                            verdict: None,
                            fails: 0,
                            pending_wake_at: take("pending_wake_at"),
                            worker_session: None,
                            created_at: e.at.clone(),
                            updated_at: e.at.clone(),
                            worker: Worker::default(),
                            events: vec![],
                        },
                    );
                }
            }
            _ => {
                let Some(it) = id.as_ref().and_then(|i| b.items.get_mut(i)) else {
                    continue;
                };
                it.updated_at = e.at.clone();
                if let Some(w) = take("pending_wake_at") {
                    it.pending_wake_at = Some(w);
                }
                match e.action.as_str() {
                    "bind" => it.worker_session = take("worker_session"),
                    "decide" => {
                        it.decision = take("decision");
                        it.round += 1;
                        it.pending_wake_at = take("pending_wake_at");
                    }
                    "verdict" => {
                        it.verdict = take("verdict");
                        match d.get("fails").and_then(|f| f.as_u64()) {
                            Some(n) => it.fails = n as u32,
                            None if it.verdict.as_deref() == Some("fail") => it.fails += 1,
                            None => {}
                        }
                    }
                    "accept" => it.state = "accepted".into(),
                    "close" => it.state = take("state").unwrap_or_else(|| "abandoned".into()),
                    "report" => {
                        it.worker = Worker {
                            status: take("status"),
                            reason: take("reason"),
                            wake_at: take("wake_at"),
                            summary: take("summary"),
                            artifacts: d
                                .get("artifacts")
                                .and_then(|a| a.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|x| x.as_str().map(String::from))
                                        .collect()
                                })
                                .unwrap_or_default(),
                            pr: take("pr"),
                            last_report_at: Some(e.at.clone()),
                        };
                    }
                    _ => {}
                }
                it.events.push(Event {
                    data: if e.action == "report" {
                        json!({"status": d.get("status"), "text": clip(d.get("summary").and_then(|s| s.as_str()).unwrap_or(""), 500)})
                    } else {
                        d.clone()
                    },
                    ..e.clone()
                });
                if it.events.len() > 50 {
                    it.events.remove(0);
                }
            }
        }
    }
    b
}

/// Read view: filters + a size budget. Oldest closed items are dropped first and the cut is stated.
pub fn render(b: &Board, args: &Value, budget: usize) -> String {
    let compact = args
        .get("compact")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let state = sv(args, "state");
    let since = sv(args, "since").and_then(|s| DateTime::parse_from_rfc3339(&s).ok());
    let ev_n = args
        .get("events")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let one = sv(args, "item_id");
    let mut items: Vec<Item> = b
        .items
        .values()
        .filter(|i| one.as_ref().map(|o| *o == i.item_id).unwrap_or(true))
        .filter(|i| state.as_ref().map(|s| *s == i.state).unwrap_or(true))
        .filter(|i| {
            since
                .map(|t| {
                    DateTime::parse_from_rfc3339(&i.updated_at)
                        .map(|u| u >= t)
                        .unwrap_or(true)
                })
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    for i in &mut items {
        let n = ev_n.unwrap_or(if compact || one.is_none() { 0 } else { 10 });
        let keep = i.events.len().saturating_sub(n);
        i.events.drain(..keep);
        if compact {
            i.acceptance = clip(&i.acceptance, 200);
        }
    }
    let mut dropped = 0usize;
    let mk = |items: &[Item], dropped: usize| {
        let mut v = json!({"goal": b.goal, "round": b.round, "created_total": b.created_total, "items": items});
        if dropped > 0 {
            v["truncated"] = json!(format!(
                "{dropped} oldest closed item(s) omitted to fit the read budget; read them with item_id or state=..."
            ));
        }
        serde_json::to_string_pretty(&v).unwrap_or_default()
    };
    let mut out = mk(&items, 0);
    while out.chars().count() > budget && !items.is_empty() {
        // Drop the oldest closed item first; open items last.
        let idx = items.iter().position(|i| i.state != "open").unwrap_or(0);
        items.remove(idx);
        dropped += 1;
        out = mk(&items, dropped);
    }
    out
}

// ---- tools ----------------------------------------------------------------------------------

pub fn tools(engine: &Engine, session_id: &str, cwd: &Path, depth: u32) -> Vec<Arc<dyn ExtraTool>> {
    let ledger = WorkLedger::new(engine.sessions().root());
    let mut v: Vec<Arc<dyn ExtraTool>> = vec![
        Arc::new(WorkTool::new(&ledger, session_id, "work_report")),
        Arc::new(WorkTool::new(&ledger, session_id, "work_brief")),
    ];
    if depth == 0 {
        for n in [
            "work_ledger_record",
            "work_ledger_read",
            "work_ledger_rebuild",
            "work_ask_record",
        ] {
            v.push(Arc::new(WorkTool::new(&ledger, session_id, n)));
        }
        v.push(Arc::new(DispatchTool {
            ledger,
            engine: engine.clone(),
            session: session_id.into(),
            cwd: cwd.to_path_buf(),
        }));
        for n in [
            "list_sessions",
            "wait",
            "ask_question",
            "send_message",
            "nothing_to_do",
        ] {
            v.push(Arc::new(ThinTool {
                name: n,
                ledger: WorkLedger::new(engine.sessions().root()),
                engine: engine.clone(),
                session: session_id.into(),
            }));
        }
    }
    v
}

struct WorkTool {
    ledger: WorkLedger,
    session: String,
    name: &'static str,
}

impl WorkTool {
    fn new(l: &WorkLedger, session: &str, name: &'static str) -> Self {
        Self {
            ledger: l.clone(),
            session: session.into(),
            name,
        }
    }
}

#[async_trait]
impl ExtraTool for WorkTool {
    fn spec(&self) -> ToolSpec {
        let (d, s): (&str, Value) = match self.name {
            "work_report" => (
                "Report your own status on the work item you were dispatched for. status: progress|done|blocked|question. \
                 `reason` (approval|needs_human) only on blocked/question. summary is capped at 500 chars. You can write only \
                 your half of the item; the conductor owns title, acceptance, verdict and decisions.",
                json!({"type":"object","required":["status"],"properties":{
                    "status":{"type":"string","enum":WORKER_STATUSES},
                    "summary":{"type":"string"},
                    "reason":{"type":"string","enum":BLOCKED_REASONS},
                    "wake_at":{"type":"string","description":"RFC 3339, at most 24h ahead"},
                    "artifacts":{"type":"array","items":{"type":"string"}},
                    "pr":{"type":"string"}}}),
            ),
            "work_brief" => (
                "Read your work item: title, acceptance criteria, the conductor's latest decision and your last report.",
                json!({"type":"object","properties":{}}),
            ),
            "work_ledger_read" => (
                "Read the conductor work ledger (goal, items, worker reports). Filters: item_id, state, since (RFC 3339), \
                 events (n), compact. Large ledgers are cut oldest-closed-first and say so.",
                json!({"type":"object","properties":{
                    "item_id":{"type":"string"},"state":{"type":"string","enum":ITEM_STATES},
                    "since":{"type":"string"},"events":{"type":"integer"},"compact":{"type":"boolean"}}}),
            ),
            "work_ledger_rebuild" => (
                "Rebuild the work ledger from its event log, dropping torn lines. Returns item/event/removed counts.",
                json!({"type":"object","properties":{}}),
            ),
            "work_ask_record" => (
                "Record a question for the person on an item, with labelled options and (once answered) the picked label.",
                json!({"type":"object","required":["item_id","question"],"properties":{
                    "item_id":{"type":"string"},"question":{"type":"string"},
                    "options":{"type":"array","items":{"type":"string"}},"pick":{"type":"string"}}}),
            ),
            _ => (
                "Write the conductor side of the work ledger. action: goal (goal) | create (title<=200, acceptance verbatim) | \
                 bind (item_id, worker_session) | decide (item_id, decision, optional pending_wake_at<=24h) | \
                 verdict (item_id, verdict pass|fail|pending|refused|error, fails) | accept (item_id) | \
                 close (item_id, state rejected|abandoned|accepted, optional verdict).",
                json!({"type":"object","required":["action"],"properties":{
                    "action":{"type":"string","enum":["goal","create","bind","decide","verdict","accept","close"]},
                    "item_id":{"type":"string"},"goal":{"type":"string"},"title":{"type":"string"},
                    "acceptance":{"type":"string"},"worker_session":{"type":"string"},"decision":{"type":"string"},
                    "verdict":{"type":"string","enum":VERDICTS},"fails":{"type":"integer"},
                    "state":{"type":"string"},"pending_wake_at":{"type":"string"}}}),
            ),
        };
        ToolSpec {
            name: self.name.into(),
            description: d.into(),
            input_schema: s,
        }
    }
    fn read_only(&self) -> bool {
        matches!(self.name, "work_brief" | "work_ledger_read")
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let l = self.ledger.clone();
        let sid = self.session.clone();
        let name = self.name;
        let r = tokio::task::spawn_blocking(move || -> Result<String> {
            match name {
                "work_report" => {
                    let (it, clamped) = l.apply_worker(&sid, &input)?;
                    let mut o = format!(
                        "Recorded. status={} item={}",
                        it.worker.status.as_deref().unwrap_or("(unset)"),
                        it.item_id
                    );
                    if let Some((before, kept)) = clamped {
                        o.push_str(&format!(
                            " Your summary was {before} chars, over the {kept} cap: the first {kept} were stored and the rest dropped. Keep the next one shorter."
                        ));
                    }
                    Ok(o)
                }
                "work_brief" => {
                    let (conductor, it) = l
                        .find_binding(&sid)
                        .ok_or_else(|| anyhow::anyhow!("this session is not bound to an open work item"))?;
                    let b = l.fold(&conductor);
                    Ok(crate::redact::redact(&serde_json::to_string_pretty(&json!({
                        "goal": b.goal,
                        "item_id": it.item_id, "title": it.title, "acceptance": it.acceptance,
                        "round": it.round, "decision": it.decision, "state": it.state,
                        "last_report": it.worker,
                    }))?))
                }
                "work_ledger_read" => Ok(crate::redact::redact(&render(&l.fold(&sid), &input, READ_BUDGET_CHARS))),
                "work_ledger_rebuild" => {
                    let (i, e, r) = l.rebuild(&sid)?;
                    Ok(format!("Rebuilt the work ledger. items={i} events={e} removed={r}"))
                }
                "work_ask_record" => {
                    let mut a = input.clone();
                    a["action"] = json!("ask");
                    let (_, it) = l.apply_conductor(&sid, &a)?;
                    Ok(format!(
                        "Recorded ask. item={} state={}",
                        it.as_ref().map(|i| i.item_id.as_str()).unwrap_or("?"),
                        it.as_ref().map(|i| i.state.as_str()).unwrap_or("?")
                    ))
                }
                _ => {
                    let (action, it) = l.apply_conductor(&sid, &input)?;
                    Ok(match it {
                        Some(i) => format!(
                            "Recorded {action}. item={} state={} verdict={}",
                            i.item_id,
                            i.state,
                            i.verdict.as_deref().unwrap_or("(none)")
                        ),
                        None => format!("Recorded {action}. round={}", l.fold(&sid).round),
                    })
                }
            }
        })
        .await;
        match r {
            Ok(Ok(s)) => ToolOutput::ok(s),
            Ok(Err(e)) => ToolOutput::err(format!("{e:#}")),
            Err(e) => ToolOutput::err(format!("{e}")),
        }
    }
}

/// `work_dispatch`: create item -> create worker session -> bind -> seed, undoing each completed
/// step if a later one fails (a worker is never left without an item, nor an item without a worker).
struct DispatchTool {
    ledger: WorkLedger,
    engine: Engine,
    session: String,
    cwd: PathBuf,
}

#[async_trait]
impl ExtraTool for DispatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "work_dispatch".into(),
            description: "Dispatch one work item: record it, create its worker session, bind them and send the seed \
                          message, in one call. If a step fails the earlier steps are undone."
                .into(),
            input_schema: json!({"type":"object","required":["title","acceptance","agent"],"properties":{
                "title":{"type":"string"},"acceptance":{"type":"string"},
                "agent":{"type":"string","description":"Worker agent name."},
                "seed":{"type":"string","description":"First message to the worker (default: the acceptance criteria)."},
                "cwd":{"type":"string"}}}),
        }
    }
    fn requires_approval(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let l = self.ledger.clone();
        let c = &self.session;
        let agent = sv(&input, "agent").unwrap_or_else(|| crate::agents::DEFAULT_AGENT_NAME.into());
        if self.engine.load_agent(&self.cwd, &agent).is_err() {
            return ToolOutput::err(format!("unknown agent `{agent}`"));
        }
        let create = json!({"action":"create","title":input.get("title"),"acceptance":input.get("acceptance")});
        let item = match l.apply_conductor(c, &create) {
            Ok((_, Some(i))) => i,
            Ok(_) => return ToolOutput::err("create returned no item"),
            Err(e) => return ToolOutput::err(format!("create failed: {e:#}")),
        };
        let abandon = |why: &str| {
            let _ = l.apply_conductor(
                c,
                &json!({"action":"close","item_id":item.item_id,"state":"abandoned"}),
            );
            why.to_string()
        };
        let cwd = sv(&input, "cwd")
            .map(PathBuf::from)
            .unwrap_or(self.cwd.clone());
        let meta = match self.engine.new_session(Some(&agent), &cwd) {
            Ok(m) => m,
            Err(e) => {
                return ToolOutput::err(abandon(&format!(
                    "session_create failed: {e:#} (item abandoned)"
                )))
            }
        };
        let conductor = c.clone();
        let _ = self
            .engine
            .sessions()
            .update_meta(&meta.id, |m| m.created_by = Some(conductor));
        if let Err(e) = l.apply_conductor(
            c,
            &json!({"action":"bind","item_id":item.item_id,"worker_session":meta.id}),
        ) {
            let _ = self.engine.sessions().remove(&meta.id);
            return ToolOutput::err(abandon(&format!(
                "bind failed: {e:#} (session removed, item abandoned)"
            )));
        }
        let seed = sv(&input, "seed").unwrap_or_else(|| {
            format!(
                "Work item {} - {}\n\nAcceptance criteria:\n{}\n\nReport your status with work_report; read work_brief for the conductor's decisions.",
                item.item_id, item.title, item.acceptance
            )
        });
        crate::session_tools::dispatch_background(&self.engine, &meta.id, &seed);
        ToolOutput::ok(format!(
            "dispatched item={} worker_session={} agent={agent}",
            item.item_id, meta.id
        ))
    }
}

struct ThinTool {
    name: &'static str,
    ledger: WorkLedger,
    engine: Engine,
    session: String,
}

#[async_trait]
impl ExtraTool for ThinTool {
    fn spec(&self) -> ToolSpec {
        let (d, s): (&str, Value) = match self.name {
            "list_sessions" => (
                "List the worker sessions this conductor created (id, agent, title, closed, bound item).",
                json!({"type":"object","properties":{}}),
            ),
            "wait" => (
                "Sleep up to `secs` (max 300) before the next patrol cycle.",
                json!({"type":"object","required":["secs"],"properties":{"secs":{"type":"number"}}}),
            ),
            "ask_question" => (
                "Ask the person a question (delivered as a high-priority notification).",
                json!({"type":"object","required":["question"],"properties":{"question":{"type":"string"},"options":{"type":"array","items":{"type":"string"}}}}),
            ),
            "send_message" => (
                "Send the person a message (notification inbox).",
                json!({"type":"object","required":["body"],"properties":{"title":{"type":"string"},"body":{"type":"string"}}}),
            ),
            _ => (
                "Record that this patrol cycle found nothing to do.",
                json!({"type":"object","properties":{"reason":{"type":"string"}}}),
            ),
        };
        ToolSpec {
            name: self.name.into(),
            description: d.into(),
            input_schema: s,
        }
    }
    fn read_only(&self) -> bool {
        matches!(self.name, "list_sessions" | "wait" | "nothing_to_do")
    }
    async fn call(&self, input: Value) -> ToolOutput {
        match self.name {
            "list_sessions" => {
                let store = self.engine.sessions();
                let board = self.ledger.fold(&self.session);
                let rows: Vec<Value> = store
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| m.created_by.as_deref() == Some(self.session.as_str()))
                    .map(|m| {
                        let item = board
                            .items
                            .values()
                            .find(|i| i.worker_session.as_deref() == Some(m.id.as_str()))
                            .map(|i| i.item_id.clone());
                        json!({"id": m.id, "agent": m.agent, "title": m.title, "closed": m.closed, "item": item})
                    })
                    .collect();
                ToolOutput::ok(serde_json::to_string_pretty(&rows).unwrap_or_default())
            }
            "wait" => {
                let secs = input
                    .get("secs")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0)
                    .clamp(0.0, 300.0);
                tokio::time::sleep(std::time::Duration::from_secs_f64(secs)).await;
                ToolOutput::ok(format!("waited {secs:.0}s"))
            }
            "ask_question" => {
                let q = sv(&input, "question").unwrap_or_default();
                let opts = input
                    .get("options")
                    .and_then(|o| o.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(" | ")
                    })
                    .unwrap_or_default();
                let body = if opts.is_empty() {
                    q
                } else {
                    format!("{q}\nOptions: {opts}")
                };
                self.notify("Question from the conductor", &body, "high")
                    .await
            }
            "send_message" => {
                let t = sv(&input, "title").unwrap_or_else(|| "Conductor message".into());
                self.notify(&t, &sv(&input, "body").unwrap_or_default(), "normal")
                    .await
            }
            _ => {
                let _ = self.ledger.append(
                    &self.session,
                    &Event {
                        at: now(),
                        actor: "conductor".into(),
                        action: "idle".into(),
                        item_id: None,
                        data: json!({"reason": sv(&input, "reason")}),
                    },
                );
                ToolOutput::ok("recorded: nothing to do this cycle")
            }
        }
    }
}

impl ThinTool {
    async fn notify(&self, title: &str, body: &str, priority: &str) -> ToolOutput {
        match crate::notify::tool_call(
            "notify",
            &json!({"title": title, "body": body, "priority": priority, "source": "conductor"}),
        )
        .await
        {
            Some(Ok(s)) => ToolOutput::ok(s),
            Some(Err(e)) => ToolOutput::err(format!("{e:#}")),
            None => ToolOutput::err("notify unavailable"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (
        tempfile::TempDir,
        WorkLedger,
        crate::store::sessions::SessionStore,
    ) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("s");
        std::fs::create_dir_all(&root).unwrap();
        (
            d,
            WorkLedger::new(&root),
            crate::store::sessions::SessionStore::new(&root),
        )
    }

    fn worker(st: &crate::store::sessions::SessionStore, conductor: &str) -> String {
        let m = st.create("dev-team", "mock", Path::new("/tmp")).unwrap();
        let c = conductor.to_string();
        st.update_meta(&m.id, |m| m.created_by = Some(c)).unwrap();
        m.id
    }

    #[test]
    fn lifecycle_and_writer_ownership() {
        let (_d, l, st) = setup();
        let c = "cond1";
        l.apply_conductor(c, &json!({"action":"goal","goal":"ship it"}))
            .unwrap();
        let (_, it) = l
            .apply_conductor(
                c,
                &json!({"action":"create","title":"Fix bug","acceptance":"tests pass, verbatim"}),
            )
            .unwrap();
        let it = it.unwrap();
        assert_eq!(it.item_id, "w1");
        let w = worker(&st, c);
        l.apply_conductor(
            c,
            &json!({"action":"bind","item_id":"w1","worker_session":w}),
        )
        .unwrap();
        // The worker reports its half; it cannot touch conductor fields via the report args.
        let (it, clamp) = l
            .apply_worker(
                &w,
                &json!({"status":"done","summary":"fixed","pr":"http://x/1",
                "title":"HACKED","state":"accepted","verdict":"pass"}),
            )
            .unwrap();
        assert!(clamp.is_none());
        assert_eq!(it.title, "Fix bug");
        assert_eq!(it.state, "open");
        assert_eq!(it.verdict, None);
        assert_eq!(it.worker.status.as_deref(), Some("done"));
        l.apply_conductor(
            c,
            &json!({"action":"verdict","item_id":"w1","verdict":"fail"}),
        )
        .unwrap();
        assert!(l
            .apply_conductor(c, &json!({"action":"accept","item_id":"w1"}))
            .is_err());
        l.apply_conductor(
            c,
            &json!({"action":"decide","item_id":"w1","decision":"retry with more tests"}),
        )
        .unwrap();
        l.apply_conductor(
            c,
            &json!({"action":"close","item_id":"w1","state":"accepted","verdict":"pass"}),
        )
        .unwrap();
        let b = l.fold(c);
        let i = &b.items["w1"];
        assert_eq!(
            (i.state.as_str(), i.verdict.as_deref(), i.fails, i.round),
            ("accepted", Some("pass"), 1, 1)
        );
        assert_eq!(b.goal.as_deref(), Some("ship it"));
        // A closed item no longer accepts reports.
        assert!(l.apply_worker(&w, &json!({"status":"progress"})).is_err());
    }

    #[test]
    fn caps_refuse_and_summary_clamps() {
        let (_d, l, st) = setup();
        let c = "c2";
        let long = "x".repeat(TITLE_CAP + 1);
        assert!(l
            .apply_conductor(c, &json!({"action":"create","title":long,"acceptance":"a"}))
            .is_err());
        assert_eq!(l.fold(c).created_total, 0, "refusal writes nothing");
        l.apply_conductor(c, &json!({"action":"create","title":"t","acceptance":"a"}))
            .unwrap();
        let w = worker(&st, c);
        l.apply_conductor(
            c,
            &json!({"action":"bind","item_id":"w1","worker_session":w}),
        )
        .unwrap();
        let (it, clamp) = l
            .apply_worker(&w, &json!({"status":"progress","summary":"y".repeat(900)}))
            .unwrap();
        assert_eq!(clamp, Some((900, SUMMARY_CAP)));
        assert!(it.worker.summary.unwrap().contains("clipped from 900"));
        // reason only on blocked/question; bad status refused; far wake refused.
        assert!(l
            .apply_worker(&w, &json!({"status":"done","reason":"approval"}))
            .is_err());
        assert!(l
            .apply_worker(&w, &json!({"status":"blocked","reason":"approval"}))
            .is_ok());
        assert!(l.apply_worker(&w, &json!({"status":"nope"})).is_err());
        let far = (Utc::now() + Duration::hours(30)).to_rfc3339();
        assert!(l
            .apply_worker(&w, &json!({"status":"progress","wake_at":far}))
            .is_err());
        assert!(l
            .apply_conductor(
                c,
                &json!({"action":"decide","item_id":"w1","decision":"d","pending_wake_at":far})
            )
            .is_err());
    }

    #[test]
    fn bind_rules_and_unbound_worker() {
        let (_d, l, st) = setup();
        let c = "c3";
        for _ in 0..2 {
            l.apply_conductor(c, &json!({"action":"create","title":"t","acceptance":"a"}))
                .unwrap();
        }
        let w = worker(&st, c);
        let stranger = worker(&st, "someone-else");
        assert!(l
            .apply_conductor(
                c,
                &json!({"action":"bind","item_id":"w1","worker_session":stranger})
            )
            .is_err());
        l.apply_conductor(
            c,
            &json!({"action":"bind","item_id":"w1","worker_session":w}),
        )
        .unwrap();
        // One open item per worker.
        assert!(l
            .apply_conductor(
                c,
                &json!({"action":"bind","item_id":"w2","worker_session":w})
            )
            .is_err());
        assert!(l
            .apply_worker(&stranger, &json!({"status":"done"}))
            .is_err());
    }

    #[test]
    fn more_than_32_items_survive_and_read_truncates_closed_first() {
        let (_d, l, _st) = setup();
        let c = "c4";
        for n in 0..60 {
            l.apply_conductor(c, &json!({"action":"create","title":format!("item {n}"),"acceptance":"a".repeat(3000)})).unwrap();
        }
        l.apply_conductor(c, &json!({"action":"close","item_id":"w1"}))
            .unwrap();
        let b = l.fold(c);
        assert_eq!(b.items.len(), 60);
        let out = render(&b, &json!({}), 20_000);
        assert!(out.chars().count() <= 20_000 + 400);
        assert!(out.contains("truncated"));
        assert!(
            !out.contains("\"item_id\": \"w1\""),
            "closed item dropped first"
        );
        assert!(out.contains("\"item_id\": \"w60\""));
        let one = render(&b, &json!({"item_id":"w2"}), 90_000);
        assert!(one.contains("\"w2\"") && !one.contains("\"w3\""));
        let open = render(&b, &json!({"state":"abandoned","compact":true}), 90_000);
        assert!(open.contains("w1") && !open.contains("w2\""));
    }

    #[test]
    fn rebuild_drops_torn_lines() {
        let (_d, l, _st) = setup();
        let c = "c5";
        l.apply_conductor(c, &json!({"action":"create","title":"t","acceptance":"a"}))
            .unwrap();
        append_line(&l.path(c).unwrap(), "{not json").unwrap();
        let (items, events, removed) = l.rebuild(c).unwrap();
        assert_eq!((items, events, removed), (1, 1, 1));
        assert_eq!(l.rebuild(c).unwrap().2, 0);
        assert!(l.path("../x").is_err());
    }

    #[tokio::test]
    async fn worker_tool_has_no_conductor_fields_and_brief_works() {
        let (d, l, st) = setup();
        let c = "c6";
        l.apply_conductor(c, &json!({"action":"create","title":"T","acceptance":"A"}))
            .unwrap();
        let w = worker(&st, c);
        l.apply_conductor(
            c,
            &json!({"action":"bind","item_id":"w1","worker_session":w}),
        )
        .unwrap();
        let t = WorkTool::new(&l, &w, "work_report");
        let props = t.spec().input_schema["properties"].clone();
        for k in [
            "title",
            "acceptance",
            "state",
            "verdict",
            "decision",
            "item_id",
            "round",
        ] {
            assert!(props.get(k).is_none(), "{k} exposed to worker");
        }
        let o = t
            .call(json!({"status":"progress","summary":"working"}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        let b = WorkTool::new(&l, &w, "work_brief").call(json!({})).await;
        assert!(b.content.contains("\"acceptance\": \"A\"") && b.content.contains("working"));
        drop(d);
    }
}
