//! Minimal durable task queue (SQLite) with leases, generation-fenced writes and boot reconcile.
//!
//! A row is written before its id is returned, so work the gateway accepted survives a crash.
//! On start [`TaskQ::reconcile_on_boot`] settles whatever a dead incarnation still held: rows that
//! are safe to re-run go back to `queued`, rows with unknown side effects are parked as
//! `awaiting_adapter` for the owner to settle by hand. The queue is the scheduling source of truth;
//! run folders and checkpoints remain evidence referenced from `result_ref`.
use crate::cron::AgentRunner;
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const STATES: [&str; 7] = [
    "queued",
    "claimed",
    "running",
    "awaiting_adapter",
    "done",
    "failed",
    "cancelled",
];
pub const TERMINAL: [&str; 3] = ["done", "failed", "cancelled"];
pub const DEFAULT_LEASE_SECS: i64 = 300;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

pub fn queue_file() -> PathBuf {
    crate::paths::home().join("tasks").join("taskq.db")
}

/// The one validated transition table. `cancelled` is reachable from every non-terminal state.
pub fn check_transition(from: &str, to: &str) -> Result<()> {
    let ok = match (from, to) {
        ("queued", "claimed") => true,
        ("claimed", "running" | "queued" | "failed") => true,
        ("running", "done" | "failed" | "queued" | "awaiting_adapter") => true,
        ("awaiting_adapter", "queued" | "running" | "done" | "failed") => true,
        (f, "cancelled") => !TERMINAL.contains(&f),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        bail!("illegal task transition {from} -> {to}")
    }
}

/// Whether re-running a row after a crash can repeat an external effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    None,
    Idempotent,
    Unknown,
}
impl SideEffect {
    fn as_str(self) -> &'static str {
        match self {
            SideEffect::None => "none",
            SideEffect::Idempotent => "idempotent",
            SideEffect::Unknown => "unknown",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "none" => SideEffect::None,
            "idempotent" => SideEffect::Idempotent,
            _ => SideEffect::Unknown,
        }
    }
    fn safe_to_rerun(self) -> bool {
        self != SideEffect::Unknown
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskRecord {
    pub id: String,
    pub kind: String,
    pub lane: String,
    pub params: Value,
    pub state: String,
    pub attempts: u32,
    pub max_attempts: u32,
    pub next_run_at: Option<f64>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub generation: i64,
    pub progress: Option<Value>,
    pub result_ref: Option<String>,
    pub idempotency_key: Option<String>,
    pub side_effect: SideEffect,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Default)]
pub struct NewTask {
    pub kind: String,
    /// Fairness lane (e.g. owning session); defaults to "system".
    pub lane: Option<String>,
    pub params: Value,
    pub idempotency_key: Option<String>,
    pub side_effect: Option<SideEffect>,
    pub max_attempts: Option<u32>,
    pub run_at: Option<f64>,
}

/// A write against a row whose generation moved on (reclaimed or cancelled meanwhile).
#[derive(Debug)]
pub struct StaleGeneration(pub String);
impl std::fmt::Display for StaleGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stale generation for task {}", self.0)
    }
}
impl std::error::Error for StaleGeneration {}

pub fn now_ts() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  lane TEXT NOT NULL DEFAULT 'system',
  params_json TEXT NOT NULL,
  state TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  max_attempts INTEGER NOT NULL DEFAULT 3,
  next_run_at REAL,
  lease_owner TEXT,
  lease_expires_at REAL,
  generation INTEGER NOT NULL DEFAULT 0,
  progress_json TEXT,
  result_ref TEXT,
  idempotency_key TEXT,
  side_effect TEXT NOT NULL DEFAULT 'unknown',
  created_at REAL NOT NULL,
  updated_at REAL NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS tasks_idem ON tasks(idempotency_key);
CREATE INDEX IF NOT EXISTS tasks_dispatch ON tasks(state, next_run_at, created_at);
CREATE INDEX IF NOT EXISTS tasks_lane ON tasks(lane, state);
CREATE TABLE IF NOT EXISTS task_events (
  task_id TEXT NOT NULL, seq INTEGER NOT NULL, ts REAL NOT NULL, kind TEXT NOT NULL, data_json TEXT,
  PRIMARY KEY (task_id, seq)
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
";
pub const SCHEMA_VERSION: i64 = 1;

const COLS: &str = "id,kind,lane,params_json,state,attempts,max_attempts,next_run_at,lease_owner,lease_expires_at,generation,progress_json,result_ref,idempotency_key,side_effect,created_at,updated_at";

fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    let params: String = r.get(3)?;
    let progress: Option<String> = r.get(11)?;
    let se: String = r.get(14)?;
    Ok(TaskRecord {
        id: r.get(0)?,
        kind: r.get(1)?,
        lane: r.get(2)?,
        params: serde_json::from_str(&params).unwrap_or(Value::Null),
        state: r.get(4)?,
        attempts: r.get::<_, i64>(5)? as u32,
        max_attempts: r.get::<_, i64>(6)? as u32,
        next_run_at: r.get(7)?,
        lease_owner: r.get(8)?,
        lease_expires_at: r.get(9)?,
        generation: r.get(10)?,
        progress: progress.and_then(|p| serde_json::from_str(&p).ok()),
        result_ref: r.get(12)?,
        idempotency_key: r.get(13)?,
        side_effect: SideEffect::parse(&se),
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    })
}

pub struct TaskQ {
    conn: Mutex<Connection>,
    /// Where finished tasks' outputs are kept as evidence (`result_ref` points here); none for
    /// in-memory queues.
    results_dir: Option<PathBuf>,
}

/// Largest result kept per task.
const MAX_RESULT_BYTES: usize = 64 * 1024;

/// How an operator settles a row parked in `awaiting_adapter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolve {
    Done,
    Failed,
    Requeue,
}

/// Row filters of `taskq list`.
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub state: Option<String>,
    pub lane: Option<String>,
    pub kind: Option<String>,
    /// Matches the row's `session` parameter or its lane (the owning session).
    pub session: Option<String>,
}

/// What [`TaskQ::reconcile_on_boot`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reconciled {
    pub requeued: Vec<String>,
    pub awaiting_adapter: Vec<String>,
    pub failed: Vec<String>,
}

impl TaskQ {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut q = Self::init(conn)?;
        q.results_dir = path.parent().map(|p| p.join("results"));
        Ok(q)
    }
    pub fn open_default() -> Result<Self> {
        Self::open(&queue_file())
    }
    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        let cur: Option<i64> = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|v| v.parse().ok());
        if cur.is_some_and(|v| v > SCHEMA_VERSION) {
            bail!("task queue schema is newer than this build");
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version',?)",
            [SCHEMA_VERSION.to_string()],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
            results_dir: None,
        })
    }

    /// Keep a finished task's output (redacted, bounded) and return its path for `result_ref`.
    pub fn save_result(&self, id: &str, text: &str) -> Option<String> {
        let dir = self.results_dir.as_ref()?;
        let safe: String = id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        if safe.is_empty() {
            return None;
        }
        let mut body = crate::redact::redact(text);
        if body.len() > MAX_RESULT_BYTES {
            let mut cut = MAX_RESULT_BYTES;
            while !body.is_char_boundary(cut) {
                cut -= 1;
            }
            body.truncate(cut);
            body.push_str("\n[truncated]");
        }
        let path = dir.join(format!("{safe}.txt"));
        std::fs::create_dir_all(dir).ok()?;
        crate::store::atomic_write(&path, body.as_bytes()).ok()?;
        Some(path.to_string_lossy().into_owned())
    }

    fn event(conn: &Connection, id: &str, kind: &str, data: Value) -> Result<()> {
        conn.execute(
            "INSERT INTO task_events(task_id,seq,ts,kind,data_json) VALUES(?1,(SELECT COALESCE(MAX(seq),0)+1 FROM task_events WHERE task_id=?1),?2,?3,?4)",
            params![id, now_ts(), kind, data.to_string()],
        )?;
        Ok(())
    }

    fn get_in(conn: &Connection, id: &str) -> Result<Option<TaskRecord>> {
        Ok(conn
            .query_row(
                &format!("SELECT {COLS} FROM tasks WHERE id=?"),
                [id],
                row_to_record,
            )
            .optional()?)
    }

    /// Persist a new task (write-before-ack). With an idempotency key already present, the
    /// existing row is returned and nothing is written.
    pub fn accept(&self, n: NewTask) -> Result<TaskRecord> {
        if n.kind.trim().is_empty() {
            bail!("task needs a kind");
        }
        if let Err(e) = crate::governance::effective().permits_cron(None) {
            bail!("governance: {e}");
        }
        let mut guard = self.conn.lock().unwrap();
        // One write transaction for lookup + insert: another process using the same key cannot
        // slip in between and trip the unique index.
        let conn = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(k) = &n.idempotency_key {
            let hit: Option<String> = conn
                .query_row("SELECT id FROM tasks WHERE idempotency_key=?", [k], |r| {
                    r.get(0)
                })
                .optional()?;
            if let Some(id) = hit {
                return Self::get_in(&conn, &id)?.ok_or_else(|| anyhow!("row vanished"));
            }
        }
        let id = format!("tq-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let now = now_ts();
        conn.execute(
            "INSERT INTO tasks(id,kind,lane,params_json,state,max_attempts,next_run_at,idempotency_key,side_effect,created_at,updated_at) VALUES(?,?,?,?,'queued',?,?,?,?,?,?)",
            params![
                id,
                n.kind,
                n.lane.unwrap_or_else(|| "system".into()),
                n.params.to_string(),
                n.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS),
                n.run_at,
                n.idempotency_key,
                n.side_effect.unwrap_or(SideEffect::Unknown).as_str(),
                now,
                now
            ],
        )?;
        Self::event(&conn, &id, "accepted", serde_json::json!({}))?;
        let rec = Self::get_in(&conn, &id)?.ok_or_else(|| anyhow!("row vanished"))?;
        conn.commit()?;
        Ok(rec)
    }

    pub fn get(&self, id: &str) -> Result<Option<TaskRecord>> {
        let conn = self.conn.lock().unwrap();
        if let Some(r) = Self::get_in(&conn, id)? {
            return Ok(Some(r));
        }
        // Unique id prefix.
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM tasks WHERE id LIKE ?||'%' LIMIT 2")?
            .query_map([id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        match ids.as_slice() {
            [one] => Self::get_in(&conn, one),
            _ => Ok(None),
        }
    }

    /// Filtered listing, newest first.
    pub fn list_filtered(&self, f: &ListFilter, limit: usize) -> Result<Vec<TaskRecord>> {
        let mut rows = self.list(f.state.as_deref(), usize::MAX / 2)?;
        rows.retain(|t| {
            f.lane.as_ref().is_none_or(|l| &t.lane == l)
                && f.kind.as_ref().is_none_or(|k| &t.kind == k)
                && f.session.as_ref().is_none_or(|s| {
                    &t.lane == s || t.params.get("session").and_then(|v| v.as_str()) == Some(s)
                })
        });
        rows.truncate(limit);
        Ok(rows)
    }

    /// Settle a row parked in `awaiting_adapter` (a crash left its side effects unknown).
    pub fn resolve(&self, id: &str, how: Resolve) -> Result<TaskRecord> {
        let mut guard = self.conn.lock().unwrap();
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cur = Self::get_in(&tx, id)?.ok_or_else(|| anyhow!("no such task '{id}'"))?;
        if cur.state != "awaiting_adapter" {
            bail!("task {} is {}, not awaiting_adapter", cur.id, cur.state);
        }
        let to = match how {
            Resolve::Done => "done",
            Resolve::Failed => "failed",
            Resolve::Requeue => "queued",
        };
        check_transition(&cur.state, to)?;
        tx.execute(
            "UPDATE tasks SET state=?2, generation=generation+1, next_run_at=NULL, lease_owner=NULL, lease_expires_at=NULL, updated_at=?3 WHERE id=?1",
            params![cur.id, to, now_ts()],
        )?;
        Self::event(&tx, &cur.id, "resolved", serde_json::json!({"to": to}))?;
        let rec = Self::get_in(&tx, &cur.id)?.ok_or_else(|| anyhow!("row vanished"))?;
        tx.commit()?;
        Ok(rec)
    }

    pub fn list(&self, state: Option<&str>, limit: usize) -> Result<Vec<TaskRecord>> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {COLS} FROM tasks {} ORDER BY created_at DESC LIMIT ?",
            if state.is_some() {
                "WHERE state=?1"
            } else {
                ""
            }
        );
        let mut st = conn.prepare(&sql)?;
        let rows = match state {
            Some(s) => st.query_map(params![s, limit as i64], row_to_record)?,
            None => st.query_map(params![limit as i64], row_to_record)?,
        };
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn counts(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut st =
            conn.prepare("SELECT state, COUNT(*) FROM tasks GROUP BY state ORDER BY state")?;
        let v = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    pub fn events(&self, id: &str) -> Result<Vec<(String, Value)>> {
        let conn = self.conn.lock().unwrap();
        let mut st =
            conn.prepare("SELECT kind, data_json FROM task_events WHERE task_id=? ORDER BY seq")?;
        let v = st
            .query_map([id], |r| {
                let d: Option<String> = r.get(1)?;
                Ok((
                    r.get::<_, String>(0)?,
                    d.and_then(|d| serde_json::from_str(&d).ok())
                        .unwrap_or(Value::Null),
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    /// Atomically claim the next eligible queued task for `owner`: due (`next_run_at`), fair across
    /// lanes (the lane with the fewest rows in flight first), oldest first. Bumps `attempts` and
    /// the generation; the returned record's generation fences every later write.
    pub fn claim(&self, owner: &str, lease_secs: i64, now: f64) -> Result<Option<TaskRecord>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id: Option<String> = tx
            .query_row(
                "SELECT t.id FROM tasks t WHERE t.state='queued' AND (t.next_run_at IS NULL OR t.next_run_at<=?1)
                 ORDER BY (SELECT COUNT(*) FROM tasks a WHERE a.lane=t.lane AND a.state IN ('claimed','running')) ASC, t.created_at ASC LIMIT 1",
                [now],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE tasks SET state='claimed', lease_owner=?2, lease_expires_at=?3, attempts=attempts+1, generation=generation+1, next_run_at=NULL, updated_at=?4 WHERE id=?1",
            params![id, owner, now + lease_secs as f64, now],
        )?;
        Self::event(&tx, &id, "claimed", serde_json::json!({"owner": owner}))?;
        let rec = Self::get_in(&tx, &id)?;
        tx.commit()?;
        Ok(rec)
    }

    fn fenced<T>(
        &self,
        id: &str,
        generation: i64,
        f: impl FnOnce(&Connection, &TaskRecord) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self.conn.lock().unwrap();
        // The generation check and the write happen under one write lock, so a cancel or
        // reclaim from another process cannot land between them.
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cur = Self::get_in(&tx, id)?.ok_or_else(|| anyhow!("no such task '{id}'"))?;
        if cur.generation != generation {
            Self::event(
                &tx,
                id,
                "stale_result",
                serde_json::json!({"expected": generation, "actual": cur.generation}),
            )?;
            tx.commit()?;
            return Err(StaleGeneration(id.into()).into());
        }
        let r = f(&tx, &cur);
        tx.commit()?;
        r
    }

    /// Generation-fenced state change (validated against the transition table).
    pub fn transition(&self, id: &str, generation: i64, to: &str) -> Result<()> {
        self.fenced(id, generation, |c, cur| {
            if let Err(e) = check_transition(&cur.state, to) {
                Self::event(
                    c,
                    id,
                    "rejected_transition",
                    serde_json::json!({"from": cur.state, "to": to}),
                )?;
                return Err(e);
            }
            c.execute(
                "UPDATE tasks SET state=?2, updated_at=?3 WHERE id=?1",
                params![id, to, now_ts()],
            )?;
            Self::event(
                c,
                id,
                "transition",
                serde_json::json!({"from": cur.state, "to": to}),
            )
        })
    }

    pub fn record_progress(&self, id: &str, generation: i64, progress: &Value) -> Result<()> {
        self.fenced(id, generation, |c, _| {
            c.execute(
                "UPDATE tasks SET progress_json=?2, updated_at=?3 WHERE id=?1",
                params![id, progress.to_string(), now_ts()],
            )?;
            Ok(())
        })
    }

    /// Extend the lease of a task this worker still owns.
    pub fn renew(&self, id: &str, generation: i64, lease_secs: i64) -> Result<()> {
        self.fenced(id, generation, |c, _| {
            c.execute(
                "UPDATE tasks SET lease_expires_at=?2, updated_at=?3 WHERE id=?1",
                params![id, now_ts() + lease_secs as f64, now_ts()],
            )?;
            Ok(())
        })
    }

    /// Settle a task as `done` or `failed`, recording where its evidence lives.
    pub fn finish(
        &self,
        id: &str,
        generation: i64,
        ok: bool,
        result_ref: Option<&str>,
    ) -> Result<()> {
        self.finish_with(id, generation, ok, result_ref, None)
    }

    /// [`finish`](Self::finish) recording why a task failed in its event log.
    pub fn finish_with(
        &self,
        id: &str,
        generation: i64,
        ok: bool,
        result_ref: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        self.fenced(id, generation, |c, cur| {
            let to = if ok { "done" } else { "failed" };
            // A claimed row that never started may fail directly; done needs running.
            check_transition(&cur.state, to)?;
            c.execute(
                "UPDATE tasks SET state=?2, result_ref=?3, lease_owner=NULL, lease_expires_at=NULL, updated_at=?4 WHERE id=?1",
                params![id, to, result_ref, now_ts()],
            )?;
            Self::event(
                c,
                id,
                "finished",
                serde_json::json!({"ok": ok, "error": error.map(crate::redact::redact)}),
            )
        })
    }

    /// Put a claimed/running task back on the queue to run again at `run_at` (retry/backoff).
    /// Past `max_attempts` the task fails instead.
    pub fn defer(&self, id: &str, generation: i64, run_at: f64) -> Result<String> {
        self.defer_with(id, generation, run_at, None)
    }

    /// [`defer`](Self::defer) recording the (redacted) failure that caused the retry.
    pub fn defer_with(
        &self,
        id: &str,
        generation: i64,
        run_at: f64,
        error: Option<&str>,
    ) -> Result<String> {
        let error = error.map(|e| {
            crate::redact::redact(e)
                .chars()
                .take(500)
                .collect::<String>()
        });
        self.fenced(id, generation, |c, cur| {
            if cur.attempts >= cur.max_attempts {
                check_transition(&cur.state, "failed")?;
                c.execute(
                    "UPDATE tasks SET state='failed', lease_owner=NULL, lease_expires_at=NULL, updated_at=?2 WHERE id=?1",
                    params![id, now_ts()],
                )?;
                Self::event(
                    c,
                    id,
                    "exhausted",
                    serde_json::json!({"attempts": cur.attempts, "error": error}),
                )?;
                return Ok("failed".to_string());
            }
            check_transition(&cur.state, "queued")?;
            c.execute(
                "UPDATE tasks SET state='queued', next_run_at=?2, lease_owner=NULL, lease_expires_at=NULL, updated_at=?3 WHERE id=?1",
                params![id, run_at, now_ts()],
            )?;
            Self::event(
                c,
                id,
                "deferred",
                serde_json::json!({"until": run_at, "error": error}),
            )?;
            Ok("queued".to_string())
        })
    }

    /// Cancel from any non-terminal state. Bumps the generation so an in-flight worker's later
    /// writes are fenced out. Returns false when the task is unknown or already terminal.
    pub fn cancel(&self, id: &str) -> Result<bool> {
        let mut guard = self.conn.lock().unwrap();
        let conn = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(cur) = Self::get_in(&conn, id)? else {
            return Ok(false);
        };
        if TERMINAL.contains(&cur.state.as_str()) {
            return Ok(false);
        }
        conn.execute(
            "UPDATE tasks SET state='cancelled', generation=generation+1, lease_owner=NULL, lease_expires_at=NULL, updated_at=?2 WHERE id=?1",
            params![id, now_ts()],
        )?;
        Self::event(
            &conn,
            id,
            "cancelled",
            serde_json::json!({"from": cur.state}),
        )?;
        conn.commit()?;
        Ok(true)
    }

    /// Settle rows a dead incarnation still owned: claimed/running rows whose lease has expired
    /// (running workers renew theirs, so a live worker in another process is never touched).
    /// With `current_owner`, that owner's own rows are left alone.
    pub fn reconcile_on_boot(&self, current_owner: Option<&str>, now: f64) -> Result<Reconciled> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows: Vec<TaskRecord> = {
            let mut st = tx.prepare(&format!(
                "SELECT {COLS} FROM tasks WHERE state IN ('claimed','running') AND (?1 IS NULL OR lease_owner IS NOT ?1) AND (lease_expires_at IS NULL OR lease_expires_at<?2)"
            ))?;
            let collected = st
                .query_map(params![current_owner, now], row_to_record)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        let mut rep = Reconciled::default();
        for r in rows {
            let (to, bucket) = if r.attempts >= r.max_attempts {
                ("failed", &mut rep.failed)
            } else if r.state == "claimed" || r.side_effect.safe_to_rerun() {
                // Never started, or safe to repeat.
                ("queued", &mut rep.requeued)
            } else {
                ("awaiting_adapter", &mut rep.awaiting_adapter)
            };
            tx.execute(
                "UPDATE tasks SET state=?2, lease_owner=NULL, lease_expires_at=NULL, generation=generation+1, updated_at=?3 WHERE id=?1",
                params![r.id, to, now],
            )?;
            Self::event(
                &tx,
                &r.id,
                "recovered",
                serde_json::json!({"from": r.state, "to": to, "lost_owner": r.lease_owner}),
            )?;
            bucket.push(r.id);
        }
        tx.commit()?;
        Ok(rep)
    }
}

/// Claim and execute one task of kind `agent` (`params`: `agent`, `prompt`, optional `session`,
/// `cwd`). Returns the task id, or None when nothing was due.
pub async fn run_one(
    q: &TaskQ,
    runner: &Arc<dyn AgentRunner>,
    owner: &str,
) -> Result<Option<String>> {
    run_one_with(q, runner, owner, DEFAULT_LEASE_SECS).await
}

/// `run_one` with an explicit lease length. The lease is renewed three times per period while
/// the task runs, so a long agent turn is not mistaken for a dead worker.
pub async fn run_one_with(
    q: &TaskQ,
    runner: &Arc<dyn AgentRunner>,
    owner: &str,
    lease_secs: i64,
) -> Result<Option<String>> {
    let Some(t) = q.claim(owner, lease_secs, now_ts())? else {
        return Ok(None);
    };
    let g = t.generation;
    let deadline = t.params.get("deadline_at").and_then(|v| v.as_f64());
    if deadline.is_some_and(|d| d <= now_ts()) {
        // Too late to be worth starting.
        q.finish_with(
            &t.id,
            g,
            false,
            None,
            Some("deadline passed before the task started"),
        )?;
        return Ok(Some(t.id));
    }
    q.transition(&t.id, g, "running")?;
    let task = t.clone();
    let work = async {
        match deadline {
            Some(d) => {
                let left = Duration::from_secs_f64((d - now_ts()).max(0.0));
                tokio::time::timeout(left, run_task(&task, runner))
                    .await
                    .unwrap_or_else(|_| Err(DeadlineExceeded.into()))
            }
            None => run_task(&task, runner).await,
        }
    };
    tokio::pin!(work);
    let mut tick = tokio::time::interval(Duration::from_secs_f64(lease_secs.max(1) as f64 / 3.0));
    tick.tick().await;
    let outcome = loop {
        tokio::select! {
            r = &mut work => break r,
            _ = tick.tick() => {
                if let Err(e) = q.renew(&t.id, g, lease_secs) {
                    // Fenced out (cancelled/reclaimed): keep running to the end; the result is
                    // discarded below.
                    tracing::debug!("taskq {}: lease renewal failed ({e})", t.id);
                }
            }
        }
    };
    settle_outcome(q, &t, g, outcome)?;
    Ok(Some(t.id))
}

/// A task ran past its `deadline_at`: failed outright, not retried.
#[derive(Debug)]
struct DeadlineExceeded;
impl std::fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("deadline exceeded")
    }
}
impl std::error::Error for DeadlineExceeded {}

async fn run_task(t: &TaskRecord, runner: &Arc<dyn AgentRunner>) -> Result<String> {
    match t.kind.as_str() {
        "agent" => {
            let p = &t.params;
            let s = |k: &str| p.get(k).and_then(|v| v.as_str()).map(String::from);
            let prompt = s("prompt").ok_or_else(|| anyhow!("agent task has no prompt"));
            match prompt {
                Err(e) => Err(e),
                Ok(prompt) => {
                    let agent = s("agent").unwrap_or_else(|| "dev-team".into());
                    // A queued wake of an existing session carries that session's open ledger.
                    let prompt = match s("session") {
                        Some(sess) => format!(
                            "{}{prompt}",
                            crate::ledger_tools::wake_prefix(&crate::paths::sessions_dir(), &sess)
                        ),
                        None => prompt,
                    };
                    match s("cwd") {
                        Some(cwd) => {
                            crate::governance::with_surface(
                                "taskq",
                                runner.run_in(&agent, &prompt, s("session"), Path::new(&cwd)),
                            )
                            .await
                        }
                        None => {
                            crate::governance::with_surface(
                                "taskq",
                                runner.run(&agent, &prompt, s("session")),
                            )
                            .await
                        }
                    }
                }
            }
        }
        k => Err(anyhow!("no handler for task kind '{k}'")),
    }
}

fn settle_outcome(q: &TaskQ, t: &TaskRecord, g: i64, outcome: Result<String>) -> Result<()> {
    // A cancel (or reclaim) while running fences these writes out; that is not an error here.
    let settle = match &outcome {
        Ok(text) => {
            let evidence = q.save_result(&t.id, text);
            q.finish_with(&t.id, g, true, evidence.as_deref(), None)
        }
        Err(e) if e.downcast_ref::<DeadlineExceeded>().is_some() => {
            q.finish_with(&t.id, g, false, None, Some(&format!("{e}")))
        }
        Err(e) => {
            tracing::warn!("taskq {} failed: {e:#}", t.id);
            let backoff = now_ts() + 30.0 * t.attempts as f64;
            q.defer_with(&t.id, g, backoff, Some(&format!("{e:#}")))
                .map(|_| ())
        }
    };
    match settle {
        Ok(()) => {}
        Err(e) if e.downcast_ref::<StaleGeneration>().is_some() => {
            tracing::info!("taskq {}: result discarded ({e})", t.id)
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Worker loop: reconcile once, then drain due tasks every `poll` until `stop` flips.
pub async fn run_worker(
    q: Arc<TaskQ>,
    runner: Arc<dyn AgentRunner>,
    poll: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let owner = format!(
        "gw-{}-{}",
        std::process::id(),
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let rec = q.reconcile_on_boot(Some(&owner), now_ts())?;
    if !(rec.requeued.is_empty() && rec.awaiting_adapter.is_empty() && rec.failed.is_empty()) {
        tracing::warn!(
            "taskq reconcile: {} requeued, {} awaiting adapter, {} failed",
            rec.requeued.len(),
            rec.awaiting_adapter.len(),
            rec.failed.len()
        );
    }
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        // A row left claimed/running by a failed run is only reclaimable once its lease lapses.
        if let Err(e) = q.reconcile_on_boot(Some(&owner), now_ts()) {
            tracing::warn!("taskq reconcile: {e:#}");
        }
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            match run_one(&q, &runner, &owner).await {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("taskq worker: {e:#}");
                    break;
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(poll) => {}
            r = stop.changed() => { if r.is_err() || *stop.borrow() { return Ok(()); } }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// CLI

#[derive(Subcommand, Debug)]
pub enum TaskqCmd {
    /// Queue an agent task (runs when a gateway worker, or `taskq run`, picks it up).
    Add {
        prompt: Vec<String>,
        #[arg(long, short)]
        agent: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        lane: Option<String>,
        /// The task may be re-run after a crash without repeating an external effect.
        #[arg(long)]
        idempotent: bool,
        /// Do not start before this time (RFC 3339, `YYYY-MM-DD HH:MM`, `in 10m`, `tomorrow 9am`).
        #[arg(long = "run-at")]
        run_at: Option<String>,
        #[arg(long = "max-attempts")]
        max_attempts: Option<u32>,
        /// Working directory (default: the current one).
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        /// Give up (fail, no retry) if not finished by this time.
        #[arg(long)]
        deadline: Option<String>,
    },
    List {
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        lane: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// Owning session (the row's session parameter or lane).
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show one task with its event log.
    Show {
        id: String,
        /// Also print the saved result.
        #[arg(long)]
        result: bool,
    },
    /// Settle a row parked in awaiting_adapter after a crash.
    Resolve {
        id: String,
        /// The work finished.
        #[arg(long, group = "how")]
        done: bool,
        /// The work did not happen or failed.
        #[arg(long, group = "how")]
        failed: bool,
        /// Run it again.
        #[arg(long, group = "how")]
        requeue: bool,
    },
    Cancel {
        id: String,
    },
    /// Counts per state.
    Stats,
    /// Settle rows a crashed worker left claimed or running.
    Reconcile,
    /// Run due tasks once and exit.
    Run,
}

pub async fn run_cmd(cmd: TaskqCmd, runner: impl FnOnce() -> Arc<dyn AgentRunner>) -> Result<()> {
    let q = TaskQ::open_default()?;
    match cmd {
        TaskqCmd::Add {
            prompt,
            agent,
            idempotency_key,
            lane,
            idempotent,
            run_at,
            max_attempts,
            cwd,
            model,
            deadline,
        } => {
            let when = |s: Option<String>| -> Result<Option<f64>> {
                s.map(|s| {
                    crate::cron::parse_time_in(&s, crate::cron::JobTz::Local, chrono::Utc::now())
                        .map(|t| t.timestamp_millis() as f64 / 1000.0)
                })
                .transpose()
            };
            let (run_at, deadline) = (when(run_at)?, when(deadline)?);
            let cwd = match cwd {
                Some(c) => c,
                None => std::env::current_dir()?,
            };
            let mut params = serde_json::json!({
                "agent": agent.unwrap_or_else(|| "dev-team".into()),
                "prompt": prompt.join(" "),
                "cwd": cwd.to_string_lossy(),
            });
            if let Some(m) = model {
                params["model"] = serde_json::json!(m);
            }
            if let Some(d) = deadline {
                params["deadline_at"] = serde_json::json!(d);
            }
            let t = q.accept(NewTask {
                kind: "agent".into(),
                lane,
                params,
                max_attempts,
                run_at,
                idempotency_key,
                side_effect: Some(if idempotent {
                    SideEffect::Idempotent
                } else {
                    SideEffect::Unknown
                }),
            })?;
            println!("{}", t.id);
        }
        TaskqCmd::List {
            state,
            lane,
            kind,
            session,
            limit,
        } => {
            if let Some(s) = &state {
                if !STATES.contains(&s.as_str()) {
                    bail!("unknown state '{s}' ({})", STATES.join(", "));
                }
            }
            let f = ListFilter {
                state,
                lane,
                kind,
                session,
            };
            for t in q.list_filtered(&f, limit)? {
                println!(
                    "{}\t{}\t{}\tattempts={}\t{}{}",
                    t.id,
                    t.state,
                    t.kind,
                    t.attempts,
                    t.lane,
                    t.result_ref
                        .as_ref()
                        .map(|r| format!("\tresult={r}"))
                        .unwrap_or_default()
                );
            }
        }
        TaskqCmd::Show { id, result } => {
            let t = q.get(&id)?.ok_or_else(|| anyhow!("no such task '{id}'"))?;
            println!("{}", serde_json::to_string_pretty(&t)?);
            for (k, d) in q.events(&t.id)? {
                println!("event {k} {d}");
            }
            if result {
                match t.result_ref.as_deref().map(std::fs::read_to_string) {
                    Some(Ok(text)) => println!("--- result ---\n{text}"),
                    Some(Err(e)) => println!("(result unreadable: {e})"),
                    None => println!("(no result saved)"),
                }
            }
        }
        TaskqCmd::Resolve {
            id,
            done,
            failed,
            requeue,
        } => {
            let how = match (done, failed, requeue) {
                (true, false, false) => Resolve::Done,
                (false, true, false) => Resolve::Failed,
                (false, false, true) => Resolve::Requeue,
                _ => bail!("pass exactly one of --done, --failed, --requeue"),
            };
            let t = q.get(&id)?.ok_or_else(|| anyhow!("no such task '{id}'"))?;
            let r = q.resolve(&t.id, how)?;
            println!("{} -> {}", r.id, r.state);
        }
        TaskqCmd::Cancel { id } => {
            let t = q.get(&id)?.ok_or_else(|| anyhow!("no such task '{id}'"))?;
            if !q.cancel(&t.id)? {
                bail!("task {} is already {}", t.id, t.state);
            }
            println!("cancelled {}", t.id);
        }
        TaskqCmd::Stats => {
            for (s, n) in q.counts()? {
                println!("{s}\t{n}");
            }
        }
        TaskqCmd::Reconcile => {
            let r = q.reconcile_on_boot(None, now_ts())?;
            println!(
                "requeued={} awaiting_adapter={} failed={}",
                r.requeued.len(),
                r.awaiting_adapter.len(),
                r.failed.len()
            );
        }
        TaskqCmd::Run => {
            let runner = runner();
            let mut n = 0;
            while run_one(&q, &runner, "cli").await?.is_some() {
                n += 1;
            }
            println!("ran {n} task(s)");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::testutil::FakeRunner;
    use serde_json::json;

    fn nt(kind: &str) -> NewTask {
        NewTask {
            kind: kind.into(),
            params: json!({"prompt": "hi"}),
            ..Default::default()
        }
    }

    #[test]
    fn transition_table() {
        assert!(check_transition("queued", "claimed").is_ok());
        assert!(check_transition("running", "done").is_ok());
        assert!(check_transition("queued", "cancelled").is_ok());
        assert!(check_transition("done", "cancelled").is_err());
        assert!(check_transition("queued", "done").is_err());
        assert!(check_transition("failed", "running").is_err());
    }

    #[test]
    fn accept_is_idempotent_and_claim_is_fenced() {
        let q = TaskQ::in_memory().unwrap();
        let a = q
            .accept(NewTask {
                idempotency_key: Some("k".into()),
                ..nt("agent")
            })
            .unwrap();
        let b = q
            .accept(NewTask {
                idempotency_key: Some("k".into()),
                ..nt("agent")
            })
            .unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(q.list(None, 10).unwrap().len(), 1);
        let c = q.claim("w1", 60, now_ts()).unwrap().unwrap();
        assert_eq!(
            (c.state.as_str(), c.attempts, c.generation),
            ("claimed", 1, 1)
        );
        assert!(q.claim("w2", 60, now_ts()).unwrap().is_none());
        q.transition(&c.id, c.generation, "running").unwrap();
        // Illegal transition is rejected and logged.
        assert!(q.transition(&c.id, c.generation, "claimed").is_err());
        // Stale generation is fenced out.
        let err = q.finish(&c.id, c.generation + 5, true, None).unwrap_err();
        assert!(err.downcast_ref::<StaleGeneration>().is_some());
        q.finish(&c.id, c.generation, true, Some("runs/1")).unwrap();
        let done = q.get(&c.id).unwrap().unwrap();
        assert_eq!(done.state, "done");
        assert_eq!(done.result_ref.as_deref(), Some("runs/1"));
        let kinds: Vec<String> = q.events(&c.id).unwrap().into_iter().map(|e| e.0).collect();
        assert!(kinds.contains(&"stale_result".to_string()));
        assert!(kinds.contains(&"rejected_transition".to_string()));
        // Prefix lookup.
        assert_eq!(q.get(&c.id[..6]).unwrap().unwrap().id, c.id);
    }

    #[test]
    fn claim_respects_next_run_and_lane_fairness() {
        let q = TaskQ::in_memory().unwrap();
        let now = now_ts();
        q.accept(NewTask {
            run_at: Some(now + 1000.0),
            ..nt("agent")
        })
        .unwrap();
        assert!(q.claim("w", 60, now).unwrap().is_none());
        assert!(q.claim("w", 60, now + 2000.0).unwrap().is_some());
        // Lane "busy" already has one in flight; "idle" goes first even though it is newer.
        let q = TaskQ::in_memory().unwrap();
        let lane = |l: &str| NewTask {
            lane: Some(l.into()),
            ..nt("agent")
        };
        q.accept(lane("busy")).unwrap();
        let first = q.claim("w", 60, now_ts()).unwrap().unwrap();
        assert_eq!(first.lane, "busy");
        q.accept(lane("busy")).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let idle = q.accept(lane("idle")).unwrap();
        assert_eq!(q.claim("w", 60, now_ts()).unwrap().unwrap().id, idle.id);
    }

    #[test]
    fn defer_retries_then_fails_and_cancel_fences() {
        let q = TaskQ::in_memory().unwrap();
        let t = q
            .accept(NewTask {
                max_attempts: Some(2),
                ..nt("agent")
            })
            .unwrap();
        let c = q.claim("w", 60, now_ts()).unwrap().unwrap();
        assert_eq!(
            q.defer(&c.id, c.generation, now_ts() - 1.0).unwrap(),
            "queued"
        );
        let c2 = q.claim("w", 60, now_ts()).unwrap().unwrap();
        assert_eq!(c2.attempts, 2);
        assert_eq!(q.defer(&c2.id, c2.generation, now_ts()).unwrap(), "failed");
        assert_eq!(q.get(&t.id).unwrap().unwrap().state, "failed");
        // Cancel while running fences the worker's later write.
        let t2 = q.accept(nt("agent")).unwrap();
        let c3 = q.claim("w", 60, now_ts()).unwrap().unwrap();
        q.transition(&t2.id, c3.generation, "running").unwrap();
        assert!(q.cancel(&t2.id).unwrap());
        assert!(q.finish(&t2.id, c3.generation, true, None).is_err());
        assert_eq!(q.get(&t2.id).unwrap().unwrap().state, "cancelled");
        assert!(!q.cancel(&t2.id).unwrap());
        assert!(!q.cancel("nope").unwrap());
    }

    #[test]
    fn reconcile_settles_dead_incarnations() {
        let q = TaskQ::in_memory().unwrap();
        let mk = |se| NewTask {
            side_effect: Some(se),
            ..nt("agent")
        };
        let safe = q.accept(mk(SideEffect::Idempotent)).unwrap();
        let unsafe_ = q.accept(mk(SideEffect::Unknown)).unwrap();
        let never_started = q.accept(mk(SideEffect::Unknown)).unwrap();
        let live = q.accept(mk(SideEffect::Unknown)).unwrap();
        for id in [&safe.id, &unsafe_.id] {
            let c = q.claim("dead", 60, now_ts()).unwrap().unwrap();
            assert_eq!(&c.id, id);
            q.transition(&c.id, c.generation, "running").unwrap();
        }
        let c = q.claim("dead", 60, now_ts()).unwrap().unwrap();
        assert_eq!(c.id, never_started.id);
        // A row held by the current owner with a live lease is left alone.
        let l = q.claim("me", 600, now_ts()).unwrap().unwrap();
        assert_eq!(l.id, live.id);
        // Leases are only honoured while unexpired: at t+120s the dead workers' 60s leases have
        // lapsed, while "me" (600s lease) is still live.
        let rep = q.reconcile_on_boot(Some("me"), now_ts() + 120.0).unwrap();
        assert_eq!(rep.requeued.len(), 2);
        assert!(rep.requeued.contains(&safe.id) && rep.requeued.contains(&never_started.id));
        assert_eq!(rep.awaiting_adapter, vec![unsafe_.id.clone()]);
        assert_eq!(q.get(&live.id).unwrap().unwrap().state, "claimed");
        assert_eq!(
            q.get(&unsafe_.id).unwrap().unwrap().state,
            "awaiting_adapter"
        );
        // Recovered rows are claimable again; the dead worker's old generation is fenced.
        let again = q.claim("me", 60, now_ts()).unwrap().unwrap();
        assert!(again.generation > 1);
        // Exhausted attempts fail instead of requeueing.
        let q2 = TaskQ::in_memory().unwrap();
        let t = q2
            .accept(NewTask {
                max_attempts: Some(1),
                side_effect: Some(SideEffect::None),
                ..nt("agent")
            })
            .unwrap();
        let c = q2.claim("dead", 60, now_ts()).unwrap().unwrap();
        q2.transition(&c.id, c.generation, "running").unwrap();
        assert_eq!(
            q2.reconcile_on_boot(Some("me"), now_ts() + 120.0)
                .unwrap()
                .failed,
            vec![t.id]
        );
    }

    #[test]
    fn live_lease_of_another_owner_is_not_reclaimed() {
        let q = TaskQ::in_memory().unwrap();
        let t = q.accept(nt("agent")).unwrap();
        let c = q.claim("cli", 300, now_ts()).unwrap().unwrap();
        q.transition(&t.id, c.generation, "running").unwrap();
        // A gateway booting next to a live `taskq run` must leave the row alone.
        let rep = q.reconcile_on_boot(Some("gw-1"), now_ts()).unwrap();
        assert_eq!(rep, Reconciled::default());
        q.finish(&t.id, c.generation, true, None).unwrap();
        assert_eq!(q.get(&t.id).unwrap().unwrap().state, "done");
    }

    #[test]
    fn cancel_in_another_connection_is_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("taskq.db");
        let worker = TaskQ::open(&p).unwrap();
        let cli = TaskQ::open(&p).unwrap();
        let t = worker.accept(nt("agent")).unwrap();
        let c = worker.claim("w", 60, now_ts()).unwrap().unwrap();
        worker.transition(&t.id, c.generation, "running").unwrap();
        assert!(cli.cancel(&t.id).unwrap());
        let e = worker.finish(&t.id, c.generation, true, None).unwrap_err();
        assert!(e.downcast_ref::<StaleGeneration>().is_some());
        assert_eq!(worker.get(&t.id).unwrap().unwrap().state, "cancelled");
        // Same idempotency key from two connections yields one row.
        let k = |q: &TaskQ| {
            q.accept(NewTask {
                idempotency_key: Some("k".into()),
                ..nt("agent")
            })
            .unwrap()
            .id
        };
        assert_eq!(k(&worker), k(&cli));
    }

    #[tokio::test]
    async fn long_running_task_keeps_its_lease() {
        struct Slow;
        #[async_trait::async_trait]
        impl AgentRunner for Slow {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                tokio::time::sleep(Duration::from_millis(3500)).await;
                Ok("ok".into())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("taskq.db");
        let q = Arc::new(TaskQ::open(&p).unwrap());
        let other = TaskQ::open(&p).unwrap();
        let t = q
            .accept(NewTask {
                params: json!({"prompt": "x"}),
                ..nt("agent")
            })
            .unwrap();
        let runner: Arc<dyn AgentRunner> = Arc::new(Slow);
        let q2 = q.clone();
        let job = tokio::spawn(async move { run_one_with(&q2, &runner, "w", 3).await });
        tokio::time::sleep(Duration::from_millis(3200)).await;
        // Past the original 3s lease, but renewed: another process's reconcile leaves it be.
        let rep = other.reconcile_on_boot(None, now_ts()).unwrap();
        assert_eq!(rep, Reconciled::default());
        job.await.unwrap().unwrap();
        assert_eq!(q.get(&t.id).unwrap().unwrap().state, "done");
    }

    #[test]
    fn durable_across_reopen() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("q/taskq.db");
        let id = {
            let q = TaskQ::open(&p).unwrap();
            q.accept(nt("agent")).unwrap().id
        };
        let q = TaskQ::open(&p).unwrap();
        assert_eq!(q.get(&id).unwrap().unwrap().state, "queued");
        assert_eq!(q.counts().unwrap(), vec![("queued".to_string(), 1)]);
    }

    #[tokio::test]
    async fn run_one_executes_agent_tasks_and_retries_failures() {
        let q = TaskQ::in_memory().unwrap();
        let ok = q
            .accept(NewTask {
                params: json!({"agent": "a", "prompt": "do it", "session": "s1"}),
                ..nt("agent")
            })
            .unwrap();
        let fake = FakeRunner::new(vec![Ok("fine"), Err("boom")]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        assert_eq!(
            run_one(&q, &runner, "w").await.unwrap().as_deref(),
            Some(ok.id.as_str())
        );
        assert_eq!(q.get(&ok.id).unwrap().unwrap().state, "done");
        assert_eq!(
            fake.calls()[0],
            ("a".into(), "do it".into(), Some("s1".into()))
        );
        let bad = q.accept(nt("agent")).unwrap();
        run_one(&q, &runner, "w").await.unwrap();
        let b = q.get(&bad.id).unwrap().unwrap();
        // Failed attempt goes back to the queue with a backoff.
        assert_eq!(b.state, "queued");
        assert!(b.next_run_at.unwrap() > now_ts());
        // Unknown kinds fail through the same retry path.
        let q = TaskQ::in_memory().unwrap();
        q.accept(NewTask {
            max_attempts: Some(1),
            ..nt("mystery")
        })
        .unwrap();
        run_one(&q, &runner, "w").await.unwrap();
        assert_eq!(q.list(Some("failed"), 5).unwrap().len(), 1);
        assert!(run_one(&q, &runner, "w").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn worker_loop_reconciles_drains_and_stops() {
        let q = Arc::new(TaskQ::in_memory().unwrap());
        // A row a dead worker left running (idempotent) is recovered and then executed.
        let t = q
            .accept(NewTask {
                side_effect: Some(SideEffect::Idempotent),
                ..nt("agent")
            })
            .unwrap();
        // Its lease has already lapsed.
        let c = q.claim("dead", -5, now_ts()).unwrap().unwrap();
        q.transition(&c.id, c.generation, "running").unwrap();
        let fake = FakeRunner::new(vec![Ok("ok")]);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let h = tokio::spawn(run_worker(q.clone(), fake, Duration::from_millis(20), rx));
        tokio::time::sleep(Duration::from_millis(200)).await;
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(q.get(&t.id).unwrap().unwrap().state, "done");
    }

    // ---- outcomes, resolve, filters, deadline ---------------------------------------------

    #[tokio::test]
    async fn outcomes_are_saved_and_failures_recorded() {
        let d = tempfile::tempdir().unwrap();
        let q = TaskQ::open(&d.path().join("tasks").join("taskq.db")).unwrap();
        let ok = q
            .accept(NewTask {
                kind: "agent".into(),
                params: serde_json::json!({"prompt":"say hi"}),
                ..Default::default()
            })
            .unwrap();
        let bad = q
            .accept(NewTask {
                kind: "agent".into(),
                params: serde_json::json!({"prompt":"explode"}),
                max_attempts: Some(1),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![
            Ok("hello token sk-abcdefghijklmnopqrstuvwxyz0123456789"),
            Err("provider blew up"),
        ]);
        let runner: Arc<dyn AgentRunner> = fake;
        run_one(&q, &runner, "t").await.unwrap();
        run_one(&q, &runner, "t").await.unwrap();
        let ok = q.get(&ok.id).unwrap().unwrap();
        assert_eq!(ok.state, "done");
        let text = std::fs::read_to_string(ok.result_ref.as_ref().unwrap()).unwrap();
        assert!(
            text.contains("hello") && !text.contains("sk-abcdefghijklmnop"),
            "{text}"
        );
        let bad = q.get(&bad.id).unwrap().unwrap();
        assert_eq!(bad.state, "failed");
        let ev = q.events(&bad.id).unwrap();
        let (_, data) = ev.iter().find(|(k, _)| k == "exhausted").unwrap();
        assert!(
            data["error"].as_str().unwrap().contains("provider blew up"),
            "{data}"
        );
    }

    #[test]
    fn resolve_settles_awaiting_adapter_rows_only() {
        let q = TaskQ::in_memory().unwrap();
        let t = q.accept(nt("agent")).unwrap();
        assert!(
            q.resolve(&t.id, Resolve::Done).is_err(),
            "queued rows are not parked"
        );
        let c = q.claim("w1", 60, now_ts()).unwrap().unwrap();
        q.transition(&t.id, c.generation, "running").unwrap();
        q.transition(&t.id, c.generation, "awaiting_adapter")
            .unwrap();
        let r = q.resolve(&t.id, Resolve::Requeue).unwrap();
        assert_eq!(r.state, "queued");
        let c = q.claim("w1", 60, now_ts()).unwrap().unwrap();
        q.transition(&t.id, c.generation, "running").unwrap();
        q.transition(&t.id, c.generation, "awaiting_adapter")
            .unwrap();
        assert_eq!(q.resolve(&t.id, Resolve::Failed).unwrap().state, "failed");
        assert!(q
            .events(&t.id)
            .unwrap()
            .iter()
            .any(|(k, _)| k == "resolved"));
    }

    #[test]
    fn list_filters_by_lane_kind_and_session() {
        let q = TaskQ::in_memory().unwrap();
        let mk = |kind: &str, lane: &str, session: Option<&str>| {
            q.accept(NewTask {
                kind: kind.into(),
                lane: Some(lane.into()),
                params: serde_json::json!({"session": session}),
                ..Default::default()
            })
            .unwrap()
        };
        mk("agent", "a", Some("s1"));
        mk("agent", "b", None);
        mk("cron", "a", None);
        let n = |f: ListFilter| q.list_filtered(&f, 50).unwrap().len();
        assert_eq!(n(ListFilter::default()), 3);
        assert_eq!(
            n(ListFilter {
                lane: Some("a".into()),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            n(ListFilter {
                kind: Some("cron".into()),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            n(ListFilter {
                session: Some("s1".into()),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            n(ListFilter {
                session: Some("b".into()),
                ..Default::default()
            }),
            1,
            "lane doubles as session"
        );
    }

    #[tokio::test]
    async fn deadline_fails_without_retry() {
        let q = TaskQ::in_memory().unwrap();
        let expired = q
            .accept(NewTask {
                kind: "agent".into(),
                params: serde_json::json!({"prompt":"late", "deadline_at": now_ts() - 5.0}),
                ..Default::default()
            })
            .unwrap();
        let fake = FakeRunner::new(vec![]);
        let runner: Arc<dyn AgentRunner> = fake.clone();
        run_one(&q, &runner, "t").await.unwrap();
        assert_eq!(q.get(&expired.id).unwrap().unwrap().state, "failed");
        assert!(fake.calls().is_empty(), "never started");

        struct Slow;
        #[async_trait::async_trait]
        impl AgentRunner for Slow {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("x".into())
            }
        }
        let t = q
            .accept(NewTask {
                kind: "agent".into(),
                params: serde_json::json!({"prompt":"slow", "deadline_at": now_ts() + 0.3}),
                ..Default::default()
            })
            .unwrap();
        let slow: Arc<dyn AgentRunner> = Arc::new(Slow);
        run_one(&q, &slow, "t").await.unwrap();
        let r = q.get(&t.id).unwrap().unwrap();
        assert_eq!(r.state, "failed", "a missed deadline is final, not retried");
        let ev = q.events(&t.id).unwrap();
        assert!(ev
            .iter()
            .any(|(k, d)| k == "finished"
                && d["error"].as_str().is_some_and(|e| e.contains("deadline"))));
    }
}
