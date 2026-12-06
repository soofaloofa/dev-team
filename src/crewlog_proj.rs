//! Crew-log projections: every view of a session log is a fold of its entries. Six panel folds
//! (`status`, `usage`, `timeline`, `tools`, `approvals`, `subagents`), each reading one unit,
//! applied incrementally (`Projector::update` resumes past its watermark) or cold.
//! Deferred versus the Python spec: the slot-keyed and cross-log folds, savepoints, the push.
use crate::store::crewlog::{CrewLog, Entry, Header};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const PANEL_FOLDS: [&str; 6] = [
    "status",
    "usage",
    "timeline",
    "tools",
    "approvals",
    "subagents",
];

/// Cap on retained subagent rows; past it a new dispatch is counted in `omitted`, not stored.
pub const OPEN_RETAIN_LIMIT: usize = 512;
pub const ID_LIMIT: usize = 128;
pub const TIMELINE_LIMIT: usize = 200;

pub trait Fold: Send {
    fn apply(&mut self, e: &Entry);
    fn view(&self) -> Value;
}

pub fn new_fold(name: &str, header: &Header) -> Option<Box<dyn Fold>> {
    Some(match name {
        "status" => Box::new(Status::new(header)),
        "usage" => Box::<Usage>::default(),
        "timeline" => Box::<Timeline>::default(),
        "tools" => Box::<Tools>::default(),
        "approvals" => Box::<Approvals>::default(),
        "subagents" => Box::<Subagents>::default(),
        _ => return None,
    })
}

/// Cold fold of one named projection.
pub fn fold(name: &str, header: &Header, entries: &[Entry]) -> Option<Value> {
    let mut f = new_fold(name, header)?;
    for e in entries {
        f.apply(e);
    }
    Some(f.view())
}

/// All panel folds, advanced together past a shared watermark.
pub struct Projector {
    folds: Vec<(&'static str, Box<dyn Fold>)>,
    pub watermark: u64,
}

impl Projector {
    pub fn new(header: &Header) -> Self {
        let folds = PANEL_FOLDS
            .iter()
            .filter_map(|n| new_fold(n, header).map(|f| (*n, f)))
            .collect();
        Self {
            folds,
            watermark: 0,
        }
    }
    pub fn apply(&mut self, e: &Entry) {
        if e.seq <= self.watermark {
            return;
        }
        for (_, f) in &mut self.folds {
            f.apply(e);
        }
        self.watermark = e.seq;
    }
    /// Fold whatever the log gained since the last call. Returns how many entries applied.
    pub fn update(&mut self, log: &CrewLog) -> Result<usize, crate::store::crewlog::CrewLogError> {
        let new = log.iter_from(self.watermark + 1, None)?;
        let n = new.len();
        for e in &new {
            self.apply(e);
        }
        Ok(n)
    }
    pub fn view(&self, name: &str) -> Option<Value> {
        self.folds
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, f)| f.view())
    }
    pub fn view_all(&self) -> Value {
        let mut m = Map::new();
        for (n, f) in &self.folds {
            m.insert((*n).into(), f.view());
        }
        m.insert("asOfSeq".into(), json!(self.watermark));
        Value::Object(m)
    }
}

fn num(v: Option<f64>) -> Value {
    v.map(|x| json!(x)).unwrap_or(Value::Null)
}

fn cost(e: &Entry) -> Option<f64> {
    // `cost_usd` is what this port records; `credits` is the Python name for the same slot.
    e.f64("cost_usd")
        .or_else(|| e.f64("credits"))
        .filter(|c| c.is_finite())
}

// ---------------------------------------------------------------------------------------------
// status

pub struct Status {
    lifecycle: &'static str,
    agent: Option<String>,
    owner: Option<String>,
    slot: Option<String>,
    cwd: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    open_turn: Option<(u64, Option<u64>)>,
    resumed: bool,
    close_reason: Option<String>,
    turns_started: u64,
    turns_completed: u64,
    turns_refused: u64,
    last_stop_reason: Option<String>,
    dropped_count: u64,
    dropped_bytes: u64,
    last_seq: u64,
    last_time: u64,
}

impl Status {
    fn new(h: &Header) -> Self {
        let g = |k: &str| h.extra.get(k).and_then(Value::as_str).map(String::from);
        Self {
            lifecycle: "open",
            agent: g("agent"),
            owner: g("owner"),
            slot: g("slot"),
            cwd: g("cwd"),
            model: None,
            provider: None,
            open_turn: None,
            resumed: false,
            close_reason: None,
            turns_started: 0,
            turns_completed: 0,
            turns_refused: 0,
            last_stop_reason: None,
            dropped_count: 0,
            dropped_bytes: 0,
            last_seq: 0,
            last_time: 0,
        }
    }
}

impl Fold for Status {
    fn apply(&mut self, e: &Entry) {
        self.last_seq = e.seq;
        self.last_time = e.time;
        let s = |k: &str| e.str(k).map(String::from);
        match e.type_.as_str() {
            "session/opened" => {
                self.lifecycle = "open";
                self.resumed = e.data.get("resumed") == Some(&Value::Bool(true));
                self.agent = s("agent").or(self.agent.take());
                self.owner = s("owner").or(self.owner.take());
                self.slot = s("slot").or(self.slot.take());
                self.cwd = s("cwd").or(self.cwd.take());
            }
            "session/closed" => {
                self.lifecycle = "closed";
                self.close_reason = s("reason");
            }
            "turn/started" => {
                self.turns_started += 1;
                self.open_turn = Some((e.u64("turn").unwrap_or(0), e.u64("attempt")));
            }
            "turn/completed" => {
                self.turns_completed += 1;
                self.open_turn = None;
                self.last_stop_reason = s("stop_reason");
                if let Some(m) = s("model") {
                    self.model = Some(m);
                }
                if let Some(p) = s("provider") {
                    self.provider = Some(p);
                }
            }
            "turn/refused" => self.turns_refused += 1,
            "model/selected" => {
                self.model = s("model").or(self.model.take());
                self.provider = s("provider").or(self.provider.take());
            }
            "write/dropped" => {
                self.dropped_count += e.u64("dropped_count").unwrap_or(0);
                self.dropped_bytes += e.u64("dropped_bytes").unwrap_or(0);
            }
            _ => {}
        }
    }
    fn view(&self) -> Value {
        json!({
            "lifecycle": self.lifecycle, "close_reason": self.close_reason, "resumed": self.resumed,
            "agent": self.agent, "owner": self.owner, "slot": self.slot, "cwd": self.cwd,
            "model": self.model, "provider": self.provider,
            "open_turn": self.open_turn.map(|(t, a)| json!({"turn": t, "attempt": a.unwrap_or(1)})),
            "turns": {"started": self.turns_started, "completed": self.turns_completed,
                      "refused": self.turns_refused},
            "last_stop_reason": self.last_stop_reason,
            "dropped_writes": {"count": self.dropped_count, "bytes": self.dropped_bytes},
            "last_seq": self.last_seq, "last_time": self.last_time,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// usage

#[derive(Default, Clone)]
struct Spend {
    cost: f64,
    reported: u64,
}

#[derive(Default, Clone)]
struct Tok {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    turns: u64,
}

#[derive(Default)]
pub struct Usage {
    by_source: BTreeMap<&'static str, Spend>,
    by_model: BTreeMap<String, Tok>,
    duration_ms: u64,
    ctx_tokens: u64,
    ctx_chars: u64,
    ctx_blocks: u64,
    ctx_estimated: u64,
    occupancy: Option<(u64, u64)>,
}

impl Usage {
    fn add_tokens(&mut self, model: &str, e: &Entry, count_turn: bool) {
        let Some(t) = e.data.get("tokens") else {
            return;
        };
        let m = self.by_model.entry(model.to_string()).or_default();
        let g = |k: &str| t.get(k).and_then(Value::as_u64).unwrap_or(0);
        m.input += g("input");
        m.output += g("output");
        m.cache_read += g("cache_read");
        m.cache_write += g("cache_write");
        if count_turn {
            m.turns += 1;
        }
    }
    fn spend(&mut self, src: &'static str, e: &Entry) {
        let s = self.by_source.entry(src).or_default();
        if let Some(c) = cost(e) {
            s.cost += c;
            s.reported += 1;
        }
    }
}

impl Fold for Usage {
    fn apply(&mut self, e: &Entry) {
        match e.type_.as_str() {
            "turn/completed" => {
                let model = e.str("model").unwrap_or("unknown").to_string();
                self.add_tokens(&model, e, true);
                self.spend("turn", e);
                self.duration_ms += e.u64("duration_ms").unwrap_or(0);
                if let Some(c) = e.data.get("context") {
                    if let (Some(u), Some(w)) = (
                        c.get("used").and_then(Value::as_u64),
                        c.get("window").and_then(Value::as_u64),
                    ) {
                        self.occupancy = Some((u, w));
                    }
                }
            }
            "background/completed" => {
                let model = e.str("model").unwrap_or("unknown").to_string();
                self.add_tokens(&model, e, false);
                self.spend("background", e);
            }
            "subagent/completed" | "subagent/failed" => self.spend("subagent", e),
            "context/composed" => {
                self.ctx_tokens += e.u64("tokens").unwrap_or(0);
                self.ctx_chars += e.u64("chars").unwrap_or(0);
                self.ctx_blocks += e
                    .data
                    .get("sources")
                    .and_then(Value::as_array)
                    .map(|a| a.len() as u64)
                    .unwrap_or(0);
                if e.data.get("tokens_estimated") == Some(&Value::Bool(true)) {
                    self.ctx_estimated += 1;
                }
            }
            "compaction/applied" => self.occupancy = None,
            _ => {}
        }
    }
    fn view(&self) -> Value {
        let mut by_model = Map::new();
        let mut tot = Tok::default();
        for (k, t) in &self.by_model {
            tot.input += t.input;
            tot.output += t.output;
            tot.cache_read += t.cache_read;
            tot.cache_write += t.cache_write;
            tot.turns += t.turns;
            by_model.insert(
                k.clone(),
                json!({"input": t.input, "output": t.output, "cache_read": t.cache_read,
                       "cache_write": t.cache_write, "turns": t.turns}),
            );
        }
        let mut src = Map::new();
        let mut total_cost = 0.0;
        for k in ["turn", "background", "subagent"] {
            let s = self.by_source.get(k).cloned().unwrap_or_default();
            total_cost += s.cost;
            src.insert(
                k.into(),
                json!({"cost_usd": s.cost, "reported": s.reported}),
            );
        }
        json!({
            "cost_usd": total_cost, "cost_usd_by_source": src,
            "tokens": {"input": tot.input, "output": tot.output, "cache_read": tot.cache_read,
                       "cache_write": tot.cache_write, "total": tot.input + tot.output + tot.cache_read + tot.cache_write},
            "tokens_by_model": by_model,
            "duration_ms": self.duration_ms,
            "context": {"tokens": self.ctx_tokens, "chars": self.ctx_chars, "blocks": self.ctx_blocks,
                        "estimated_turns": self.ctx_estimated,
                        "occupancy": self.occupancy.map(|(u, w)| json!({"used": u, "window": w}))},
        })
    }
}

// ---------------------------------------------------------------------------------------------
// timeline

#[derive(Default)]
pub struct Timeline {
    rows: std::collections::VecDeque<Value>,
}

impl Timeline {
    fn summary(e: &Entry) -> Option<String> {
        let turn = e.u64("turn");
        let t = |s: &str| {
            turn.map(|n| format!("turn {n} {s}"))
                .unwrap_or_else(|| s.to_string())
        };
        Some(match e.type_.as_str() {
            "session/opened" => "session opened".into(),
            "session/closed" => format!("session closed ({})", e.str("reason").unwrap_or("?")),
            "session/adopted" | "session/released" | "session/class" | "session/spawned" => {
                e.type_.clone()
            }
            "turn/started" => t("started"),
            "turn/refused" => t(&format!("refused ({})", e.str("reason").unwrap_or("?"))),
            "turn/completed" => t(&format!(
                "{} in {}ms{}",
                e.str("stop_reason").unwrap_or("?"),
                e.u64("duration_ms").unwrap_or(0),
                cost(e).map(|c| format!(", ${c:.4}")).unwrap_or_default()
            )),
            "model/selected" => format!("model {}", e.str("model").unwrap_or("?")),
            "compaction/applied" => "context compacted".into(),
            "background/completed" => format!("background {}", e.str("kind").unwrap_or("task")),
            "write/dropped" => format!("{} entries lost", e.u64("dropped_count").unwrap_or(0)),
            "subagent/spawned" => format!("subagent {} spawned", e.str("agent_id").unwrap_or("?")),
            "subagent/completed" => {
                format!("subagent {} completed", e.str("agent_id").unwrap_or("?"))
            }
            "subagent/failed" => format!(
                "subagent {} {}",
                e.str("agent_id").unwrap_or("?"),
                e.str("outcome").unwrap_or("failed")
            ),
            _ => return None,
        })
    }
}

impl Fold for Timeline {
    fn apply(&mut self, e: &Entry) {
        // Message, step and tool entries are deliberately absent: the page route and `tools`
        // serve them, and listing them would make the timeline a second copy of the file.
        let Some(summary) = Self::summary(e) else {
            return;
        };
        if self.rows.len() >= TIMELINE_LIMIT {
            self.rows.pop_front();
        }
        self.rows.push_back(
            json!({"seq": e.seq, "time": e.time, "type": e.type_, "turn": e.u64("turn"), "summary": summary}),
        );
    }
    fn view(&self) -> Value {
        json!({"moments": self.rows, "limit": TIMELINE_LIMIT})
    }
}

// ---------------------------------------------------------------------------------------------
// tools

#[derive(Default, Clone)]
struct ToolRow {
    called: u64,
    completed: u64,
    errors: u64,
    total_ms: u64,
}

#[derive(Default)]
pub struct Tools {
    open: BTreeMap<String, (String, u64)>,
    by_name: BTreeMap<String, ToolRow>,
    called: u64,
    completed: u64,
    errors: u64,
    abandoned: u64,
    unmatched_completions: u64,
}

/// An error is `status` in refused/error/failed OR `is_error` true: two independent signals,
/// and an absent `is_error` is not a claim that the call worked.
pub fn is_tool_error(e: &Entry) -> bool {
    matches!(e.str("status"), Some("refused" | "error" | "failed"))
        || e.data.get("is_error") == Some(&Value::Bool(true))
}

impl Fold for Tools {
    fn apply(&mut self, e: &Entry) {
        match e.type_.as_str() {
            "tool/called" => {
                let name = e.str("name").unwrap_or("?").to_string();
                self.called += 1;
                self.by_name.entry(name.clone()).or_default().called += 1;
                if let Some(id) = e.str("call_id") {
                    self.open.insert(id.to_string(), (name, e.seq));
                }
            }
            "tool/completed" => {
                let id = e.str("call_id").unwrap_or("");
                let name = match self.open.remove(id) {
                    Some((n, _)) => n,
                    None => {
                        self.unmatched_completions += 1;
                        e.str("name").unwrap_or("?").to_string()
                    }
                };
                self.completed += 1;
                let row = self.by_name.entry(name).or_default();
                row.completed += 1;
                row.total_ms += e.u64("elapsed_ms").unwrap_or(0);
                if is_tool_error(e) {
                    row.errors += 1;
                    self.errors += 1;
                }
                if matches!(e.str("status"), Some("unknown" | "cancelled")) {
                    self.abandoned += 1;
                }
            }
            _ => {}
        }
    }
    fn view(&self) -> Value {
        let names: Map<String, Value> = self
            .by_name
            .iter()
            .map(|(k, r)| {
                (
                    k.clone(),
                    json!({"called": r.called, "completed": r.completed, "errors": r.errors,
                           "total_ms": r.total_ms}),
                )
            })
            .collect();
        let open: Vec<Value> = self
            .open
            .iter()
            .map(|(id, (n, s))| json!({"call_id": id, "name": n, "seq": s}))
            .collect();
        json!({
            "totals": {"called": self.called, "completed": self.completed, "errors": self.errors,
                       "open": self.open.len(), "abandoned": self.abandoned},
            "by_name": names, "open": open, "unmatched_completions": self.unmatched_completions,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// approvals

#[derive(Default)]
pub struct Approvals {
    pending: BTreeMap<String, (Option<String>, Option<String>, u64)>,
    tally: BTreeMap<String, u64>,
    decided: u64,
    unmatched: u64,
    last: Option<Value>,
}

impl Fold for Approvals {
    fn apply(&mut self, e: &Entry) {
        match e.type_.as_str() {
            "approval/requested" => {
                if let Some(id) = e.str("approval_id") {
                    self.pending.insert(
                        id.to_string(),
                        (
                            e.str("tool").map(String::from),
                            e.str("reason").map(String::from),
                            e.seq,
                        ),
                    );
                }
            }
            "approval/decided" => {
                let id = e.str("approval_id").unwrap_or("");
                if self.pending.remove(id).is_none() {
                    self.unmatched += 1;
                }
                let d = e.str("decision").unwrap_or("unknown").to_string();
                self.decided += 1;
                *self.tally.entry(d.clone()).or_default() += 1;
                self.last = Some(json!({"approval_id": id, "decision": d, "seq": e.seq}));
            }
            _ => {}
        }
    }
    fn view(&self) -> Value {
        let pending: Vec<Value> = self
            .pending
            .iter()
            .map(|(id, (t, r, s))| json!({"approval_id": id, "tool": t, "reason": r, "seq": s}))
            .collect();
        json!({"pending": pending, "decided": self.decided, "tally": self.tally,
               "unmatched_decisions": self.unmatched, "last_decision": self.last})
    }
}

// ---------------------------------------------------------------------------------------------
// subagents

struct Row {
    seq_spawned: u64,
    started_ms: u64,
    agent: Option<String>,
    model: Option<String>,
    task: String,
    outcome: Option<String>,
    ms: Option<u64>,
    cost: Option<f64>,
    reason: Option<String>,
    dismissed: bool,
}

#[derive(Default)]
pub struct Subagents {
    rows: Vec<Row>,
    index: std::collections::HashMap<String, usize>,
    omitted: u64,
    spawned: u64,
    completed: u64,
    failed: u64,
    stopped: u64,
    unknown: u64,
    closed_unmatched: u64,
}

impl Fold for Subagents {
    fn apply(&mut self, e: &Entry) {
        let id = e.str("agent_id").unwrap_or("");
        match e.type_.as_str() {
            "subagent/spawned" => {
                self.spawned += 1;
                if id.is_empty()
                    || id.len() > ID_LIMIT
                    || self.index.contains_key(id)
                    || self.rows.len() >= OPEN_RETAIN_LIMIT
                {
                    self.omitted += 1;
                    return;
                }
                self.index.insert(id.to_string(), self.rows.len());
                self.rows.push(Row {
                    seq_spawned: e.seq,
                    started_ms: e.time,
                    agent: e.str("agent").map(String::from),
                    model: e.str("model").map(String::from),
                    task: e.str("task").unwrap_or("").to_string(),
                    outcome: None,
                    ms: None,
                    cost: None,
                    reason: None,
                    dismissed: false,
                });
            }
            "subagent/completed" | "subagent/failed" => {
                let outcome = if e.type_ == "subagent/completed" {
                    "completed".to_string()
                } else {
                    e.str("outcome").unwrap_or("failed").to_string()
                };
                // Open outcome enum: an unrecognised value counts as unknown, the row keeps it.
                match outcome.as_str() {
                    "completed" => self.completed += 1,
                    "failed" => self.failed += 1,
                    "stopped" => self.stopped += 1,
                    _ => self.unknown += 1,
                }
                match self.index.get(id).copied() {
                    Some(i) => {
                        let r = &mut self.rows[i];
                        r.outcome = Some(outcome);
                        r.ms = e.u64("ms");
                        r.cost = cost(e);
                        r.reason = e.str("reason").map(String::from);
                    }
                    None => self.closed_unmatched += 1,
                }
            }
            "subagent/dismissed" => {
                if let Some(i) = self.index.get(id).copied() {
                    self.rows[i].dismissed = true;
                }
            }
            _ => {}
        }
    }
    fn view(&self) -> Value {
        let closed = self.completed + self.failed + self.stopped + self.unknown;
        let by_totals = self.spawned.saturating_sub(closed);
        let by_rows = self.rows.iter().filter(|r| r.outcome.is_none()).count() as u64;
        let running = by_totals.max(by_rows);
        let mut rows: Vec<&Row> = self.rows.iter().filter(|r| !r.dismissed).collect();
        rows.sort_by_key(|r| r.seq_spawned);
        let ids: std::collections::HashMap<usize, &String> =
            self.index.iter().map(|(k, v)| (*v, k)).collect();
        let by_id: Vec<Value> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.dismissed)
            .map(|(i, r)| {
                json!({"agent_id": ids.get(&i), "seq_spawned": r.seq_spawned, "started_ms": r.started_ms,
                       "agent": r.agent, "model": r.model, "task": r.task, "outcome": r.outcome,
                       "ms": r.ms, "cost_usd": num(r.cost), "reason": r.reason})
            })
            .collect();
        json!({
            "by_id": by_id,
            "totals": {"spawned": self.spawned, "completed": self.completed, "failed": self.failed,
                       "stopped": self.stopped, "unknown": self.unknown,
                       "closed_unmatched": self.closed_unmatched},
            "running": running,
            // `running` is a floor, not the answer, when a dispatch was omitted AND a closer
            // matched no row: it may have closed an omitted dispatch or a never-written one.
            "running_exact": !(self.omitted > 0 && self.closed_unmatched > 0),
            "omitted": self.omitted,
            "dismissed": self.rows.iter().filter(|r| r.dismissed).count(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::crewlog::{Kind, NewEntry};

    fn ne(t: &str, d: Value) -> NewEntry {
        NewEntry::gateway(t, d)
    }

    fn header() -> Header {
        Header {
            kind: Kind::Session,
            id: "s".into(),
            created_at: 0,
            extra: json!({"agent": "dev", "cwd": "/w"})
                .as_object()
                .unwrap()
                .clone(),
        }
    }

    fn entries(es: Vec<NewEntry>) -> Vec<Entry> {
        let d = tempfile::tempdir().unwrap();
        let mut l = CrewLog::create(d.path(), Kind::Session, "s", Map::new()).unwrap();
        l.append_many(es).unwrap();
        l.read_all().unwrap().0
    }

    fn sample() -> Vec<Entry> {
        entries(vec![
            ne("session/opened", json!({"resumed": false})).at(1),
            ne("turn/started", json!({"turn": 1, "depth": 0})).at(2),
            ne("tool/called", json!({"turn":1,"call_id":"a","name":"bash"})).at(3),
            ne("tool/called", json!({"turn":1,"call_id":"b","name":"read"})).at(4),
            ne("tool/completed", json!({"turn":1,"call_id":"a","name":"bash","status":"ok","is_error":false,"elapsed_ms":30})).at(5),
            ne("tool/completed", json!({"turn":1,"call_id":"zz","name":"grep","status":"ok","is_error":true})).at(6),
            ne("approval/requested", json!({"turn":1,"approval_id":"p1","tool":"bash"})).at(7),
            ne("approval/requested", json!({"turn":1,"approval_id":"p2","tool":"edit"})).at(8),
            ne("approval/decided", json!({"turn":1,"approval_id":"p1","decision":"allow"})).at(9),
            ne("subagent/spawned", json!({"agent_id":"k1","agent":"rev","task":"review"})).at(10),
            ne("subagent/spawned", json!({"agent_id":"k2"})).at(11),
            ne("subagent/completed", json!({"agent_id":"k1","ms":500,"cost_usd":0.25})).at(12),
            ne("subagent/failed", json!({"agent_id":"ghost","outcome":"weird"})).at(13),
            ne("turn/completed", json!({"turn":1,"depth":0,"stop_reason":"end_turn","duration_ms":900,
                "model":"sonnet","cost_usd":0.5,"tokens":{"input":100,"output":20,"cache_read":5,"cache_write":1},
                "context":{"used":10,"window":100}})).at(14),
            ne("background/completed", json!({"kind":"summary","model":"haiku","cost_usd":0.01,
                "tokens":{"input":9,"output":1}})).at(15),
            ne("write/dropped", json!({"dropped_count":2,"dropped_bytes":300})).at(16),
        ])
    }

    #[test]
    fn status_fold() {
        let es = sample();
        let v = fold("status", &header(), &es).unwrap();
        assert_eq!(v["lifecycle"], "open");
        assert_eq!(v["agent"], "dev");
        assert_eq!(v["model"], "sonnet");
        assert_eq!(v["open_turn"], Value::Null);
        assert_eq!(v["turns"]["completed"], 1);
        assert_eq!(v["last_stop_reason"], "end_turn");
        assert_eq!(v["dropped_writes"]["count"], 2);
        // an open turn and a close
        let mut more = es.clone();
        let extra = entries(vec![
            ne("turn/started", json!({"turn": 2, "attempt": 2})),
            ne("session/closed", json!({"reason": "user"})),
        ]);
        let v = fold("status", &header(), &extra[..1]).unwrap();
        assert_eq!(v["open_turn"], json!({"turn": 2, "attempt": 2}));
        more.extend(extra);
        let v = fold("status", &header(), &more).unwrap();
        assert_eq!(
            (v["lifecycle"].as_str(), v["close_reason"].as_str()),
            (Some("closed"), Some("user"))
        );
    }

    #[test]
    fn usage_fold_splits_sources_and_models() {
        let v = fold("usage", &header(), &sample()).unwrap();
        assert_eq!(v["tokens"]["input"], 109);
        assert_eq!(v["tokens_by_model"]["sonnet"]["turns"], 1);
        assert_eq!(v["tokens_by_model"]["haiku"]["input"], 9);
        assert_eq!(v["cost_usd_by_source"]["turn"]["cost_usd"], 0.5);
        assert_eq!(v["cost_usd_by_source"]["subagent"]["reported"], 1);
        assert_eq!(v["cost_usd_by_source"]["background"]["cost_usd"], 0.01);
        assert!((v["cost_usd"].as_f64().unwrap() - 0.76).abs() < 1e-9);
        assert_eq!(
            v["context"]["occupancy"],
            json!({"used": 10, "window": 100})
        );
    }

    #[test]
    fn tools_fold_matches_calls_and_flags_errors() {
        let v = fold("tools", &header(), &sample()).unwrap();
        assert_eq!(v["totals"]["called"], 2);
        assert_eq!(v["totals"]["completed"], 2);
        assert_eq!(v["totals"]["open"], 1);
        assert_eq!(v["open"][0]["call_id"], "b");
        assert_eq!(v["unmatched_completions"], 1);
        // is_error alone (status ok) counts as an error
        assert_eq!(v["totals"]["errors"], 1);
        assert_eq!(v["by_name"]["bash"]["total_ms"], 30);
    }

    #[test]
    fn approvals_fold() {
        let v = fold("approvals", &header(), &sample()).unwrap();
        assert_eq!(v["pending"].as_array().unwrap().len(), 1);
        assert_eq!(v["pending"][0]["approval_id"], "p2");
        assert_eq!(v["tally"]["allow"], 1);
        assert_eq!(v["last_decision"]["approval_id"], "p1");
    }

    #[test]
    fn subagents_fold_rules() {
        let v = fold("subagents", &header(), &sample()).unwrap();
        assert_eq!(v["totals"]["spawned"], 2);
        assert_eq!(v["totals"]["completed"], 1);
        // 'weird' outcome for an unknown child counts as unknown, no row
        assert_eq!(v["totals"]["unknown"], 1);
        assert_eq!(v["totals"]["closed_unmatched"], 1);
        // spawned - closed = 0 but one retained row (k2) has no closer: the row floor wins
        assert_eq!(v["running"], 1);
        assert_eq!(v["by_id"][0]["task"], "review");
        assert_eq!(v["by_id"][0]["cost_usd"], 0.25);
        assert_eq!(v["by_id"][1]["outcome"], Value::Null);
    }

    #[test]
    fn subagent_cap_omits_new_dispatches_and_dismissal_hides_rows() {
        let mut f = Subagents::default();
        let mk = |t: &str, id: &str, seq: u64| Entry {
            type_: t.into(),
            seq,
            time: seq,
            src: "gateway".into(),
            thread: None,
            ref_: None,
            ignorable: false,
            data: json!({"agent_id": id}),
        };
        for i in 0..(OPEN_RETAIN_LIMIT as u64 + 3) {
            f.apply(&mk("subagent/spawned", &format!("k{i}"), i + 1));
        }
        f.apply(&mk("subagent/spawned", "k0", 9999)); // duplicate id
        let v = f.view();
        assert_eq!(v["omitted"], 4);
        assert_eq!(v["by_id"].as_array().unwrap().len(), OPEN_RETAIN_LIMIT);
        assert_eq!(v["totals"]["spawned"], OPEN_RETAIN_LIMIT + 4);
        f.apply(&mk("subagent/dismissed", "k1", 10_000));
        f.apply(&mk("subagent/completed", "late", 10_001));
        let v = f.view();
        assert_eq!(v["dismissed"], 1);
        assert_eq!(v["by_id"].as_array().unwrap().len(), OPEN_RETAIN_LIMIT - 1);
        // omitted dispatches AND an unmatched closer: running is only a floor
        assert_eq!(v["running_exact"], false);
        assert_eq!(v["totals"]["spawned"], OPEN_RETAIN_LIMIT + 4); // dismissal never moves totals
    }

    #[test]
    fn timeline_skips_bulk_entries_and_caps() {
        let v = fold("timeline", &header(), &sample()).unwrap();
        let types: Vec<_> = v["moments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["type"].as_str().unwrap())
            .collect();
        assert!(!types
            .iter()
            .any(|t| t.starts_with("tool/") || t.starts_with("approval/")));
        assert_eq!(types[0], "session/opened");
        assert!(v["moments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["summary"].as_str().unwrap().contains("end_turn in 900ms")));
        let mut t = Timeline::default();
        for i in 0..(TIMELINE_LIMIT as u64 + 10) {
            t.apply(&Entry {
                type_: "turn/started".into(),
                seq: i + 1,
                time: 0,
                src: "gateway".into(),
                thread: None,
                ref_: None,
                ignorable: false,
                data: json!({"turn": i}),
            });
        }
        let v = t.view();
        assert_eq!(v["moments"].as_array().unwrap().len(), TIMELINE_LIMIT);
        assert_eq!(v["moments"][0]["seq"], 11);
    }

    #[test]
    fn incremental_projector_equals_cold_fold() {
        let d = tempfile::tempdir().unwrap();
        let mut l = CrewLog::create(
            d.path(),
            Kind::Session,
            "s",
            json!({"agent":"dev"}).as_object().unwrap().clone(),
        )
        .unwrap();
        let mut p = Projector::new(&l.header);
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        assert_eq!(p.update(&l).unwrap(), 1);
        l.append(ne(
            "tool/called",
            json!({"turn":1,"call_id":"a","name":"bash"}),
        ))
        .unwrap();
        l.append(ne(
            "turn/completed",
            json!({"turn":1,"stop_reason":"end_turn","cost_usd":0.1}),
        ))
        .unwrap();
        assert_eq!(p.update(&l).unwrap(), 2);
        assert_eq!(p.update(&l).unwrap(), 0);
        let (all, _) = l.read_all().unwrap();
        for n in PANEL_FOLDS {
            assert_eq!(p.view(n).unwrap(), fold(n, &l.header, &all).unwrap(), "{n}");
        }
        assert_eq!(p.view_all()["asOfSeq"], 3);
        assert!(new_fold("nope", &l.header).is_none());
    }
}
