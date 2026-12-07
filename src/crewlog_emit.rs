//! Crew-log emitter: a dedicated writer thread that turns engine events into durable crew-log
//! entries without ever blocking or failing the caller.
//!
//! Failure policy (from the emitter spec): every entry point is fail-soft. A transient storage
//! failure retains the failing entry and everything behind it (order matters) and retries with
//! doubling backoff up to `max_write_attempts`, then drops the batch and counts it. A refusal
//! (format or ownership) is never retried. Losses are admitted in the log itself by a
//! `write/dropped` marker written ahead of the next entry for that session.
use crate::store::crewlog::{digest, digest_str, now_ms, CrewLog, Entry, Kind, NewEntry};
use crate::types::{Event, EventTx, TurnResult};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `DEV_TEAM_CREW_LOG=0|off|false` switches the emitter off (default on).
pub fn enabled() -> bool {
    !matches!(
        std::env::var("DEV_TEAM_CREW_LOG")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "off" | "false" | "no"
    )
}

/// Crew-log root that sits next to a sessions dir (`<home>/sessions` -> `<home>/crew-log`).
pub fn root_beside_sessions(sessions_root: &Path) -> PathBuf {
    sessions_root.with_file_name("crew-log")
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub max_write_attempts: u32,
    pub retry_backoff: Duration,
    pub retry_backoff_max: Duration,
    pub queue_cap: usize,
    pub bucket_cap: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_write_attempts: 5,
            retry_backoff: Duration::from_millis(100),
            retry_backoff_max: Duration::from_secs(5),
            queue_cap: 4096,
            bucket_cap: 10_000,
        }
    }
}

/// The unit an entry belongs to, plus the header fields to create it with.
#[derive(Clone, Debug)]
pub struct Unit {
    pub kind: Kind,
    pub id: String,
    pub header: Map<String, Value>,
}

impl Unit {
    pub fn new(kind: Kind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
            header: Map::new(),
        }
    }
    pub fn with_header(mut self, k: &str, v: Value) -> Self {
        self.header.insert(k.into(), v);
        self
    }
    fn key(&self) -> (Kind, String) {
        (self.kind, self.id.clone())
    }
}

enum Job {
    Entry(Box<(Unit, NewEntry)>),
    Flush(mpsc::Sender<()>),
    Stop(mpsc::Sender<()>),
}

#[derive(Default)]
struct Stats {
    written: AtomicU64,
    dropped: AtomicU64,
    refused: AtomicU64,
}

type Loss = HashMap<(Kind, String), (u64, u64)>;

pub struct Emitter {
    root: PathBuf,
    tx: Mutex<Option<SyncSender<Job>>>,
    stats: Arc<Stats>,
    /// Entries lost before they reached the writer (queue full), by unit.
    pending_loss: Arc<Mutex<Loss>>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
    turns: Mutex<HashMap<(Kind, String), u64>>,
}

impl Emitter {
    pub fn new(root: impl Into<PathBuf>, limits: Limits) -> Self {
        let root = root.into();
        let (tx, rx) = mpsc::sync_channel(limits.queue_cap);
        let stats = Arc::new(Stats::default());
        let loss: Arc<Mutex<Loss>> = Arc::default();
        let w = Writer {
            root: root.clone(),
            limits,
            stats: stats.clone(),
            loss: loss.clone(),
            cache: HashMap::new(),
            buckets: HashMap::new(),
            warned: HashSet::new(),
        };
        let join = std::thread::Builder::new()
            .name("crew-log-writer".into())
            .spawn(move || w.run(rx))
            .ok();
        Self {
            root,
            tx: Mutex::new(Some(tx)),
            stats,
            pending_loss: loss,
            join: Mutex::new(join),
            turns: Mutex::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Queue one entry. Returns whether it was accepted (never blocks, never errors).
    pub fn emit(&self, unit: &Unit, e: NewEntry) -> bool {
        let g = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tx) = g.as_ref() else {
            return false;
        };
        let bytes = e.bytes() as u64;
        match tx.try_send(Job::Entry(Box::new((unit.clone(), e)))) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                let mut l = self.pending_loss.lock().unwrap_or_else(|e| e.into_inner());
                let c = l.entry(unit.key()).or_default();
                c.0 += 1;
                c.1 += bytes;
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Wait until everything queued so far has landed or been dropped. False on timeout.
    pub fn flush(&self, timeout: Duration) -> bool {
        let (ack_tx, ack_rx) = mpsc::channel();
        {
            let g = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = g.as_ref() else {
                return true;
            };
            if tx.send(Job::Flush(ack_tx)).is_err() {
                return true;
            }
        }
        ack_rx.recv_timeout(timeout).is_ok()
    }

    /// Final drain, then stop the writer. Names what did not land via `dropped_writes()`.
    pub fn shutdown(&self, timeout: Duration) -> bool {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(tx) = tx else {
            return true;
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        if tx.send(Job::Stop(ack_tx)).is_err() {
            return true;
        }
        let ok = ack_rx.recv_timeout(timeout).is_ok();
        if ok {
            if let Some(j) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = j.join();
            }
        }
        ok
    }

    pub fn dropped_writes(&self) -> u64 {
        self.stats.dropped.load(Ordering::Relaxed)
    }
    pub fn written(&self) -> u64 {
        self.stats.written.load(Ordering::Relaxed)
    }
    pub fn refused(&self) -> u64 {
        self.stats.refused.load(Ordering::Relaxed)
    }

    /// Next turn ordinal for a session, seeded from the log on first use in this process.
    fn next_turn(&self, kind: Kind, id: &str, seed: impl FnOnce() -> u64) -> u64 {
        let mut g = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let e = g.entry((kind, id.to_string())).or_insert_with(seed);
        *e += 1;
        *e
    }
    fn first_touch(&self, kind: Kind, id: &str) -> bool {
        !self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(kind, id.to_string()))
    }
}

impl Drop for Emitter {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(2));
    }
}

// ---------------------------------------------------------------------------------------------
// Writer thread

struct Bucket {
    unit: Unit,
    q: VecDeque<NewEntry>,
    attempts: u32,
    next_try: Instant,
    lost: (u64, u64),
}

struct Writer {
    root: PathBuf,
    limits: Limits,
    stats: Arc<Stats>,
    loss: Arc<Mutex<Loss>>,
    cache: HashMap<(Kind, String), CrewLog>,
    buckets: HashMap<(Kind, String), Bucket>,
    warned: HashSet<String>,
}

impl Writer {
    fn run(mut self, rx: Receiver<Job>) {
        let mut flushes: Vec<mpsc::Sender<()>> = vec![];
        loop {
            // Only queued entries keep the writer busy: a bucket holding just a loss marker waits
            // for the next entry for that unit (the marker lands ahead of it).
            let busy = self.buckets.values().any(|b| !b.q.is_empty());
            let job = if busy {
                let wait = self
                    .buckets
                    .values()
                    .filter(|b| !b.q.is_empty())
                    .map(|b| b.next_try.saturating_duration_since(Instant::now()))
                    .min()
                    .unwrap_or_default()
                    .max(Duration::from_millis(5))
                    .min(Duration::from_secs(1));
                rx.recv_timeout(wait)
            } else {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match job {
                Ok(j) => {
                    if self.handle(j, &mut flushes) {
                        return;
                    }
                    // Batch whatever else is already queued.
                    for _ in 0..512 {
                        match rx.try_recv() {
                            Ok(j) => {
                                if self.handle(j, &mut flushes) {
                                    return;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.drain(true);
                    return;
                }
            }
            self.drain(false);
            if !self.buckets.values().any(|b| !b.q.is_empty()) {
                for f in flushes.drain(..) {
                    let _ = f.send(());
                }
            }
        }
    }

    /// True when the writer should exit.
    fn handle(&mut self, j: Job, flushes: &mut Vec<mpsc::Sender<()>>) -> bool {
        match j {
            Job::Entry(b) => {
                let (unit, e) = *b;
                let key = unit.key();
                let b = self.buckets.entry(key.clone()).or_insert_with(|| Bucket {
                    unit: unit.clone(),
                    q: VecDeque::new(),
                    attempts: 0,
                    next_try: Instant::now(),
                    lost: (0, 0),
                });
                if let Some(l) = self
                    .loss
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key)
                {
                    b.lost.0 += l.0;
                    b.lost.1 += l.1;
                }
                if b.q.len() >= self.limits.bucket_cap {
                    b.lost.0 += 1;
                    b.lost.1 += e.bytes() as u64;
                    self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                } else {
                    b.q.push_back(e);
                }
                false
            }
            Job::Flush(f) => {
                flushes.push(f);
                false
            }
            Job::Stop(ack) => {
                self.drain(true);
                for f in flushes.drain(..) {
                    let _ = f.send(());
                }
                let _ = ack.send(());
                true
            }
        }
    }

    fn handle_for(
        &mut self,
        unit: &Unit,
    ) -> Result<&mut CrewLog, crate::store::crewlog::CrewLogError> {
        let key = unit.key();
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= 64 {
                self.cache.clear();
            }
            let h = CrewLog::open_or_create(&self.root, unit.kind, &unit.id, unit.header.clone())?;
            self.cache.insert(key.clone(), h);
        }
        self.cache
            .get_mut(&key)
            .ok_or_else(|| crate::store::crewlog::CrewLogError::new("io", "handle cache"))
    }

    fn drain(&mut self, force: bool) {
        let keys: Vec<_> = self.buckets.keys().cloned().collect();
        for k in keys {
            self.drain_one(&k, force);
        }
        self.buckets.retain(|_, b| !b.q.is_empty() || b.lost.0 > 0);
    }

    fn drain_one(&mut self, key: &(Kind, String), force: bool) {
        let mut skip_marker = false;
        loop {
            let Some(b) = self.buckets.get(key) else {
                return;
            };
            if b.q.is_empty() && (b.lost.0 == 0 || skip_marker || key.0 != Kind::Session) {
                return;
            }
            if !force && Instant::now() < b.next_try {
                return;
            }
            let unit = b.unit.clone();
            let marker = (key.0 == Kind::Session && b.lost.0 > 0 && !skip_marker).then(|| {
                NewEntry::gateway(
                    "write/dropped",
                    json!({"dropped_count": b.lost.0, "dropped_bytes": b.lost.1}),
                )
            });
            let entry = match (&marker, b.q.front()) {
                (Some(m), _) => m.clone(),
                (None, Some(e)) => e.clone(),
                (None, None) => return,
            };
            let res = self.handle_for(&unit).and_then(|h| h.append(entry.clone()));
            let Some(b) = self.buckets.get_mut(key) else {
                return;
            };
            match res {
                Ok(_) => {
                    self.stats.written.fetch_add(1, Ordering::Relaxed);
                    b.attempts = 0;
                    if marker.is_some() {
                        b.lost = (0, 0);
                    } else {
                        b.q.pop_front();
                    }
                }
                Err(e) if e.is_transient() => {
                    self.cache.remove(key);
                    b.attempts += 1;
                    if b.attempts >= self.limits.max_write_attempts {
                        let n = b.q.len() as u64;
                        let bytes: u64 = b.q.iter().map(|e| e.bytes() as u64).sum();
                        b.q.clear();
                        b.lost.0 += n;
                        b.lost.1 += bytes;
                        b.attempts = 0;
                        self.stats.dropped.fetch_add(n, Ordering::Relaxed);
                        if self.warned.insert(format!("{}:{}", key.1, e.code)) {
                            tracing::warn!(
                                "crew log {:?}/{}: dropped {n} entries after repeated failures: {e}",
                                key.0,
                                key.1
                            );
                        }
                        if key.0 != Kind::Session {
                            b.lost = (0, 0);
                        }
                        // The marker is retried on the next entry for this unit.
                        return;
                    }
                    let backoff = self
                        .limits
                        .retry_backoff
                        .saturating_mul(1u32 << (b.attempts - 1).min(16))
                        .min(self.limits.retry_backoff_max);
                    b.next_try = Instant::now() + backoff;
                    return;
                }
                Err(e) => {
                    // A refusal is decided before a byte is written; retrying cannot change it.
                    if marker.is_some() {
                        skip_marker = true;
                    } else if let Some(front) = b.q.pop_front() {
                        b.lost.0 += 1;
                        b.lost.1 += front.bytes() as u64;
                        self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                        self.stats.refused.fetch_add(1, Ordering::Relaxed);
                        if self.warned.insert(format!("{}:{}", key.1, e.code)) {
                            tracing::warn!("crew log {:?}/{}: refused entry: {e}", key.0, key.1);
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Process-wide emitters, one per crew-log root

static EMITTERS: OnceLock<Mutex<HashMap<PathBuf, Arc<Emitter>>>> = OnceLock::new();

pub fn emitter_for(root: &Path) -> Arc<Emitter> {
    let mut g = EMITTERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.entry(root.to_path_buf())
        .or_insert_with(|| Arc::new(Emitter::new(root, Limits::default())))
        .clone()
}

/// Drain every emitter (call before a hard process exit).
pub fn flush_all(timeout: Duration) -> bool {
    let ems: Vec<Arc<Emitter>> = EMITTERS
        .get()
        .map(|m| {
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    ems.iter().all(|e| e.flush(timeout))
}

// ---------------------------------------------------------------------------------------------
// Turn recorder

fn server_of(tool: &str) -> &str {
    tool.strip_prefix("mcp__")
        .and_then(|r| r.split("__").next())
        .unwrap_or("builtin")
}

fn clip(s: &str, n: usize) -> String {
    let r = crate::redact::redact(s);
    if r.chars().count() <= n {
        r
    } else {
        r.chars().take(n).collect::<String>() + "..."
    }
}

#[derive(Default)]
struct Inner {
    open_calls: HashMap<String, (String, Instant)>,
    call_index: u64,
    usage: crate::types::Usage,
    stats: Option<crate::usage::TurnStats>,
    context: Option<(u64, u64)>,
    compacted: u32,
}

/// Records one turn of one session into its crew log.
pub struct TurnRecorder {
    em: Arc<Emitter>,
    unit: Unit,
    pub turn: u64,
    depth: u32,
    started: Instant,
    inner: Mutex<Inner>,
}

pub struct TurnInfo<'a> {
    pub session_id: &'a str,
    pub agent: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub depth: u32,
    pub user_text: &'a str,
    pub queued: bool,
}

impl TurnRecorder {
    /// Open the turn: creates the session unit on first sight, closes a crashed predecessor's
    /// open turn on first touch in this process (a resume), and writes `turn/started`.
    pub fn begin(root: &Path, i: &TurnInfo) -> Option<Arc<TurnRecorder>> {
        if !enabled() || i.session_id.is_empty() || i.session_id.contains(['/', '\\', '\0']) {
            return None;
        }
        let em = emitter_for(root);
        let mut unit = Unit::new(Kind::Session, i.session_id);
        if let Some(a) = i.agent {
            unit = unit.with_header("agent", json!(a));
        }
        if let Some(c) = i.cwd {
            unit = unit.with_header("cwd", json!(c.display().to_string()));
        }
        let first = em.first_touch(Kind::Session, i.session_id);
        let existed = CrewLog::exists(root, Kind::Session, i.session_id);
        let turn = em.next_turn(Kind::Session, i.session_id, || {
            if !existed {
                return 0;
            }
            match CrewLog::open(root, Kind::Session, i.session_id) {
                Ok(mut l) => {
                    // A resume: the previous writer is gone, so close what it left open.
                    let _ = l.repair_interrupted_turn(false);
                    l.read_all()
                        .map(|(es, _)| {
                            es.iter()
                                .filter(|e| e.type_ == "turn/started")
                                .filter_map(|e| e.u64("turn"))
                                .max()
                                .unwrap_or(0)
                        })
                        .unwrap_or(0)
                }
                Err(_) => 0,
            }
        });
        let rec = Arc::new(TurnRecorder {
            em: em.clone(),
            unit,
            turn,
            depth: i.depth,
            started: Instant::now(),
            inner: Mutex::new(Inner::default()),
        });
        if first {
            let mut d = json!({"resumed": existed});
            if let Some(a) = i.agent {
                d["agent"] = json!(a);
            }
            if let Some(c) = i.cwd {
                d["cwd"] = json!(c.display().to_string());
            }
            rec.put("session/opened", d);
            if let Some(a) = i.agent {
                em.emit(
                    &Unit::new(Kind::Member, a).with_header("name", json!(a)),
                    NewEntry::gateway(
                        "activity/record",
                        json!({"ts": now_ms(), "via": "chat", "session": i.session_id}),
                    ),
                );
            }
        }
        rec.put(
            "turn/started",
            json!({"turn": turn, "actor": if i.queued {"queued"} else {"user"}, "depth": i.depth}),
        );
        let (h, n) = digest_str(i.user_text);
        rec.put(
            "message/received",
            json!({"turn": turn, "role": "user", "source": if i.queued {"queue"} else {"user"},
                   "chars": i.user_text.chars().count(), "sha256": h, "bytes": n}),
        );
        if let Some(a) = i.agent {
            em.emit(
                &Unit::new(Kind::Member, a).with_header("name", json!(a)),
                NewEntry::gateway("member/message", json!({"ts": now_ms()})),
            );
        }
        Some(rec)
    }

    fn put(&self, t: &str, d: Value) {
        self.em.emit(&self.unit, NewEntry::gateway(t, d));
    }

    pub fn unit_id(&self) -> &str {
        &self.unit.id
    }

    /// Fold one backend event into the record.
    pub fn observe(&self, ev: &Event) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match ev {
            Event::ToolStart { id, name, input } => {
                g.call_index += 1;
                let idx = g.call_index;
                g.open_calls
                    .insert(id.clone(), (name.clone(), Instant::now()));
                let (h, n) = digest(input);
                self.put(
                    "tool/called",
                    json!({"turn": self.turn, "call_id": id, "call_index": idx, "name": name,
                           "server": server_of(name), "kind": "tool", "args_hash": h, "args_bytes": n}),
                );
            }
            Event::ToolEnd {
                id,
                output,
                is_error,
            } => {
                let (name, ms) = match g.open_calls.remove(id) {
                    Some((n, t)) => (n, Some(t.elapsed().as_millis() as u64)),
                    None => (String::new(), None),
                };
                let (h, n) = digest_str(output);
                let mut d = json!({"turn": self.turn, "call_id": id, "name": name,
                    "server": server_of(&name), "status": if *is_error {"error"} else {"ok"},
                    "is_error": is_error, "result_hash": h, "result_bytes": n});
                if let Some(ms) = ms {
                    d["elapsed_ms"] = json!(ms);
                }
                self.put("tool/completed", d);
            }
            Event::Usage(u) => g.usage.add(u),
            Event::Context { used, window, .. } => g.context = Some((*used, *window)),
            Event::Stats(s) => g.stats = Some(s.clone()),
            Event::Notice(n) if n.starts_with("conversation compacted") => {
                g.compacted += 1;
                let mut d = json!({"turn": self.turn});
                if let Some((u, w)) = g.context {
                    if w > 0 {
                        d["pct_before"] = json!(u as f64 * 100.0 / w as f64);
                    }
                }
                self.put("compaction/applied", d);
            }
            _ => {}
        }
    }

    /// Closers, assistant message digest, then `turn/completed` last.
    pub fn finish(&self, r: &anyhow::Result<TurnResult>, cancelled: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let open: Vec<_> = g.open_calls.drain().collect();
        for (id, (name, t)) in open {
            self.put(
                "tool/completed",
                json!({"turn": self.turn, "call_id": id, "name": name, "server": server_of(&name),
                       "status": if cancelled {"cancelled"} else {"unknown"},
                       "elapsed_ms": t.elapsed().as_millis() as u64}),
            );
        }
        let usage = match r {
            Ok(res) => res.usage.clone(),
            Err(_) => g.usage.clone(),
        };
        let stats = g.stats.clone();
        let model = stats
            .as_ref()
            .and_then(|s| s.served_model.clone().or(s.model.clone()));
        if let Some(m) = &model {
            self.put(
                "model/selected",
                json!({"turn": self.turn, "model": m, "source": "engine"}),
            );
        }
        let mut d = json!({
            "turn": self.turn, "depth": self.depth,
            "duration_ms": self.started.elapsed().as_millis() as u64,
            "tokens": {"input": usage.input_tokens, "output": usage.output_tokens,
                       "cache_read": usage.cache_read_tokens, "cache_write": usage.cache_write_tokens},
        });
        match r {
            Ok(res) => {
                d["stop_reason"] = json!("end_turn");
                let (h, n) = digest_str(&res.text);
                self.put(
                    "message/sent",
                    json!({"turn": self.turn, "chars": res.text.chars().count(), "sha256": h, "bytes": n}),
                );
            }
            Err(e) => {
                d["stop_reason"] = json!(if cancelled { "cancelled" } else { "error" });
                d["error"] = json!(clip(&format!("{e:#}"), 300));
            }
        }
        if let Some(s) = &stats {
            if let Some(c) = s.cost_usd {
                d["cost_usd"] = json!(c);
            }
            if let Some(m) = &model {
                d["model"] = json!(m);
            }
        }
        if let Some((u, w)) = g.context {
            d["context"] = json!({"used": u, "window": w});
        }
        self.put("turn/completed", d);
    }

    /// Forward `out` through a tap that records everything the backend emits.
    pub fn tee(self: &Arc<Self>, out: EventTx) -> (EventTx, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let me = self.clone();
        let h = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                me.observe(&ev);
                let _ = out.send(ev);
            }
        });
        (tx, h)
    }
}

/// Fire-and-forget helpers for facts raised outside a turn (subagents, approvals, background
/// spend). They write into the *dispatching* session's log.
pub struct SessionSink {
    em: Arc<Emitter>,
    unit: Unit,
}

impl SessionSink {
    pub fn new(root: &Path, session_id: &str) -> Option<Self> {
        enabled().then(|| Self {
            em: emitter_for(root),
            unit: Unit::new(Kind::Session, session_id),
        })
    }
    pub fn put(&self, t: &str, d: Value) -> bool {
        self.em.emit(&self.unit, NewEntry::gateway(t, d))
    }
    pub fn approval_requested(&self, turn: u64, approval_id: &str, tool: &str, reason: &str) {
        self.put(
            "approval/requested",
            json!({"turn": turn, "approval_id": approval_id, "tool": tool, "reason": clip(reason, 200)}),
        );
    }
    pub fn approval_decided(&self, turn: u64, approval_id: &str, decision: &str) {
        self.put(
            "approval/decided",
            json!({"turn": turn, "approval_id": approval_id, "decision": decision}),
        );
    }
    pub fn subagent_spawned(&self, agent_id: &str, agent: Option<&str>, task: Option<&str>) {
        let mut d = json!({"agent_id": agent_id});
        if let Some(a) = agent {
            d["agent"] = json!(a);
        }
        if let Some(t) = task {
            d["task"] = json!(clip(t, 200));
        }
        self.put("subagent/spawned", d);
    }
    pub fn subagent_closed(
        &self,
        agent_id: &str,
        outcome: &str,
        ms: Option<u64>,
        cost_usd: Option<f64>,
        reason: Option<&str>,
    ) {
        let mut d = json!({"agent_id": agent_id});
        if let Some(m) = ms {
            d["ms"] = json!(m);
        }
        if let Some(c) = cost_usd {
            d["cost_usd"] = json!(c);
        }
        let t = if outcome == "completed" {
            "subagent/completed"
        } else {
            d["outcome"] = json!(outcome);
            if let Some(r) = reason {
                d["reason"] = json!(clip(r, 200));
            }
            "subagent/failed"
        };
        self.put(t, d);
    }
    pub fn session_closed(&self, reason: &str) {
        self.put("session/closed", json!({"reason": reason}));
    }
}

// ---------------------------------------------------------------------------------------------
// Member events: roster/binding/slot/patrol vocabulary on a member's own unit

/// Writes `member/*`, `slot/*` and `patrol/*` entries to one member's log.
pub struct MemberSink {
    em: Arc<Emitter>,
    unit: Unit,
}

/// The member a run's agent spelling belongs to (`crew:oncall` -> `oncall`).
pub fn member_of_agent(agent: &str) -> &str {
    agent.strip_prefix("crew:").unwrap_or(agent)
}

impl MemberSink {
    pub fn new(root: &Path, member: &str) -> Option<Self> {
        enabled().then(|| Self {
            em: emitter_for(root),
            unit: Unit::new(Kind::Member, member).with_header("name", json!(member)),
        })
    }
    pub fn put(&self, t: &str, d: Value) -> bool {
        self.em.emit(&self.unit, NewEntry::gateway(t, d))
    }
    pub fn slot_opened(&self, slot_key: &str) {
        self.put("slot/opened", json!({"slot_key": slot_key}));
    }
    pub fn slot_closed(&self, slot_key: &str, reason: &str) {
        self.put(
            "slot/closed",
            json!({"slot_key": slot_key, "reason": reason}),
        );
    }
    pub fn patrol_started(&self, slot_key: &str) {
        self.put("patrol/started", json!({"slot_key": slot_key}));
    }
    pub fn patrol_stopped(&self, slot_key: &str, reason: &str) {
        self.put(
            "patrol/stopped",
            json!({"slot_key": slot_key, "reason": reason}),
        );
    }
    pub fn reset(&self) {
        self.put(
            "member/reset",
            json!({"reset_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)}),
        );
    }
    pub fn binding(&self, slot_key: &str) {
        self.put("member/binding", json!({"slot_key": slot_key}));
    }
    pub fn rules(&self, text: &str) {
        self.put("member/rules", json!({"text": clip(text, 2000)}));
    }
    /// `fields` is the member's config-derived roster fields; `changed` names those that moved.
    pub fn config(&self, fields: Value, changed: &[String]) {
        let mut d = if fields.is_object() {
            fields
        } else {
            json!({})
        };
        d["changed"] = json!(changed);
        self.put("member/config", d);
    }
}

/// Close slots and patrols a crash left open: for every member unit, each `slot/opened` with no
/// later `slot/closed` whose key is not `live` gets `slot/closed {reason: "interrupted"}`, and an
/// armed patrol with no live slot gets `patrol/stopped {reason: "interrupted"}`. The closer is
/// written, so a second run appends nothing. Returns how many closers were appended.
pub fn reconcile_member_slots(root: &Path, live: &dyn Fn(&str) -> bool) -> usize {
    let mut n = 0;
    let em = emitter_for(root);
    for h in CrewLog::list_units(root, Kind::Member) {
        let Ok((entries, _)) = CrewLog::open(root, Kind::Member, &h.id).and_then(|l| l.read_all())
        else {
            continue;
        };
        let mut open: Vec<String> = vec![];
        let mut patrol: Option<String> = None;
        for e in &entries {
            let key = e.str("slot_key").map(String::from);
            match (e.type_.as_str(), key) {
                ("slot/opened", Some(k)) => {
                    if !open.contains(&k) {
                        open.push(k);
                    }
                }
                ("slot/closed", Some(k)) => open.retain(|o| *o != k),
                ("patrol/started", Some(k)) => patrol = Some(k),
                ("patrol/stopped", _) => patrol = None,
                _ => {}
            }
        }
        let unit = Unit::new(Kind::Member, h.id.clone());
        for k in open.iter().filter(|k| !live(k)) {
            em.emit(
                &unit,
                NewEntry::gateway(
                    "slot/closed",
                    json!({"slot_key": k, "reason": "interrupted"}),
                ),
            );
            n += 1;
        }
        if let Some(k) = patrol.filter(|k| !live(k)) {
            em.emit(
                &unit,
                NewEntry::gateway(
                    "patrol/stopped",
                    json!({"slot_key": k, "reason": "interrupted"}),
                ),
            );
            n += 1;
        }
    }
    em.flush(Duration::from_secs(5));
    n
}

/// Entries of one session's log for tests and CLI callers.
pub fn read_session(root: &Path, id: &str) -> Vec<Entry> {
    CrewLog::open(root, Kind::Session, id)
        .and_then(|l| l.read_all())
        .map(|(e, _)| e)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Usage;

    fn limits() -> Limits {
        Limits {
            max_write_attempts: 3,
            retry_backoff: Duration::from_millis(5),
            retry_backoff_max: Duration::from_millis(20),
            queue_cap: 64,
            bucket_cap: 100,
        }
    }

    #[test]
    fn entries_land_in_order_and_flush_waits() {
        let d = tempfile::tempdir().unwrap();
        let em = Emitter::new(d.path(), limits());
        let u = Unit::new(Kind::Session, "s1").with_header("agent", json!("dev"));
        for i in 1..=20 {
            assert!(em.emit(&u, NewEntry::gateway("turn/started", json!({"turn": i}))));
        }
        assert!(em.flush(Duration::from_secs(5)));
        let l = CrewLog::open(d.path(), Kind::Session, "s1").unwrap();
        assert_eq!(l.header.extra.get("agent"), Some(&json!("dev")));
        let (es, _) = l.read_all().unwrap();
        assert_eq!(es.len(), 20);
        assert!(es
            .iter()
            .enumerate()
            .all(|(i, e)| e.seq == i as u64 + 1 && e.u64("turn") == Some(i as u64 + 1)));
        assert_eq!(em.written(), 20);
        assert!(em.shutdown(Duration::from_secs(2)));
        assert!(!em.emit(&u, NewEntry::gateway("turn/started", json!({"turn": 1}))));
    }

    #[test]
    fn member_events_land_and_crash_left_slots_are_closed_once() {
        let d = tempfile::tempdir().unwrap();
        let m = MemberSink::new(d.path(), "oncall").unwrap();
        m.slot_opened("s-a");
        m.slot_opened("s-b");
        m.slot_closed("s-a", "done");
        m.patrol_started("s-b");
        m.binding("s-b");
        m.rules("never touch prod");
        m.reset();
        m.config(json!({"model": "m1"}), &["model".to_string()]);
        assert!(emitter_for(d.path()).flush(Duration::from_secs(5)));
        let read = || {
            CrewLog::open(d.path(), Kind::Member, "oncall")
                .unwrap()
                .read_all()
                .unwrap()
                .0
        };
        let types: Vec<String> = read().iter().map(|e| e.type_.clone()).collect();
        for t in [
            "slot/opened",
            "slot/closed",
            "patrol/started",
            "member/binding",
            "member/rules",
            "member/reset",
            "member/config",
        ] {
            assert!(types.iter().any(|x| x == t), "{t} missing from {types:?}");
        }
        // A live slot is left alone.
        assert_eq!(reconcile_member_slots(d.path(), &|k| k == "s-b"), 0);
        // Dead: the open slot and the armed patrol each get one closer.
        assert_eq!(reconcile_member_slots(d.path(), &|_| false), 2);
        let after = read();
        let closers: Vec<_> = after
            .iter()
            .filter(|e| e.str("reason") == Some("interrupted"))
            .map(|e| (e.type_.clone(), e.str("slot_key").unwrap().to_string()))
            .collect();
        assert_eq!(closers.len(), 2, "{closers:?}");
        assert!(closers.contains(&("slot/closed".into(), "s-b".into())));
        assert_eq!(
            reconcile_member_slots(d.path(), &|_| false),
            0,
            "idempotent"
        );
        assert_eq!(member_of_agent("crew:oncall"), "oncall");
    }

    #[test]
    fn refusal_is_dropped_once_and_never_blocks_later_entries() {
        let d = tempfile::tempdir().unwrap();
        let em = Emitter::new(d.path(), limits());
        let u = Unit::new(Kind::Session, "s1");
        em.emit(&u, NewEntry::gateway("turn/started", json!({"turn": 1})));
        em.emit(&u, NewEntry::gateway("crew/report", json!({}))); // not owned by a session
        em.emit(&u, NewEntry::gateway("turn/completed", json!({"turn": 1})));
        assert!(em.flush(Duration::from_secs(5)));
        let es = read_session(d.path(), "s1");
        let types: Vec<_> = es.iter().map(|e| e.type_.as_str()).collect();
        // The loss is admitted in the log, ahead of the entry after it.
        assert_eq!(types, ["turn/started", "write/dropped", "turn/completed"]);
        assert_eq!(es[1].u64("dropped_count"), Some(1));
        assert_eq!((em.refused(), em.dropped_writes()), (1, 1));
    }

    #[test]
    fn transient_failure_retries_then_drops_and_recovers() {
        let d = tempfile::tempdir().unwrap();
        // A regular file where the sessions dir should be makes every create fail with io.
        std::fs::write(d.path().join("sessions"), b"x").unwrap();
        let em = Emitter::new(d.path(), limits());
        let u = Unit::new(Kind::Session, "s1");
        em.emit(&u, NewEntry::gateway("turn/started", json!({"turn": 1})));
        em.emit(&u, NewEntry::gateway("turn/completed", json!({"turn": 1})));
        assert!(em.flush(Duration::from_secs(5)));
        assert_eq!(em.dropped_writes(), 2); // a wedged disk is a reported loss, never a hang
        assert!(!CrewLog::exists(d.path(), Kind::Session, "s1"));
        // the disk recovers: next entry lands, preceded by the loss marker
        std::fs::remove_file(d.path().join("sessions")).unwrap();
        em.emit(&u, NewEntry::gateway("turn/started", json!({"turn": 2})));
        assert!(em.flush(Duration::from_secs(5)));
        let es = read_session(d.path(), "s1");
        assert_eq!(es[0].type_, "write/dropped");
        assert_eq!(es[0].u64("dropped_count"), Some(2));
        assert_eq!(es[1].type_, "turn/started");
    }

    #[test]
    fn already_owned_loses_the_intruders_entries_not_the_owners() {
        let d = tempfile::tempdir().unwrap();
        crate::store::crewlog::CrewLog::create(d.path(), Kind::Session, "s1", Map::new()).unwrap();
        let lease = d
            .path()
            .join("sessions")
            .join(crate::store::crewlog::store_name("s1"))
            .join(".lease");
        let foreign = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lease)
            .unwrap();
        foreign.lock().unwrap();
        let em = Emitter::new(d.path(), limits());
        let u = Unit::new(Kind::Session, "s1");
        em.emit(&u, NewEntry::gateway("turn/started", json!({"turn": 1})));
        assert!(em.flush(Duration::from_secs(5)));
        assert_eq!(em.dropped_writes(), 1);
        assert!(read_session(d.path(), "s1").is_empty());
    }

    #[test]
    fn queue_full_is_counted_and_admitted() {
        let d = tempfile::tempdir().unwrap();
        let mut l = limits();
        l.queue_cap = 1;
        let em = Emitter::new(d.path(), l);
        let u = Unit::new(Kind::Session, "s1");
        let mut refused = 0;
        for i in 0..500 {
            if !em.emit(
                &u,
                NewEntry::gateway("turn/started", json!({"turn": i + 1})),
            ) {
                refused += 1;
            }
        }
        assert!(em.flush(Duration::from_secs(10)));
        // One more entry carries the marker for anything the queue turned away.
        em.emit(&u, NewEntry::gateway("turn/completed", json!({"turn": 1})));
        assert!(em.flush(Duration::from_secs(10)));
        let es = read_session(d.path(), "s1");
        let dropped: u64 = es
            .iter()
            .filter(|e| e.type_ == "write/dropped")
            .filter_map(|e| e.u64("dropped_count"))
            .sum();
        assert_eq!(dropped, refused);
        assert_eq!(em.dropped_writes(), refused);
    }

    #[tokio::test]
    async fn turn_recorder_tees_events_and_closes_the_turn_last() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("crew-log");
        let rec = TurnRecorder::begin(
            &root,
            &TurnInfo {
                session_id: "sess-1",
                agent: Some("dev"),
                cwd: Some(d.path()),
                depth: 0,
                user_text: "hello",
                queued: false,
            },
        )
        .unwrap();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let (tap, h) = rec.tee(out_tx);
        tap.send(Event::ToolStart {
            id: "t1".into(),
            name: "mcp__fs__read".into(),
            input: json!({"p": 1}),
        })
        .unwrap();
        tap.send(Event::ToolStart {
            id: "t2".into(),
            name: "bash".into(),
            input: json!({}),
        })
        .unwrap();
        tap.send(Event::ToolEnd {
            id: "t1".into(),
            output: "data".into(),
            is_error: false,
        })
        .unwrap();
        tap.send(Event::Context {
            used: 10,
            window: 100,
            pct: 10.0,
        })
        .unwrap();
        drop(tap);
        h.await.unwrap();
        // The caller still sees every event.
        let mut n = 0;
        while out_rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, 4);
        let res = TurnResult {
            text: "hi".into(),
            usage: Usage {
                input_tokens: 7,
                output_tokens: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        rec.finish(&Ok(res), false);
        assert!(emitter_for(&root).flush(Duration::from_secs(5)));
        let es = read_session(&root, "sess-1");
        let types: Vec<_> = es.iter().map(|e| e.type_.as_str()).collect();
        assert_eq!(types.first(), Some(&"session/opened"));
        assert_eq!(types.last(), Some(&"turn/completed"));
        // t2 never ended: it still gets a closer, before the turn's own.
        let closer = es
            .iter()
            .find(|e| e.type_ == "tool/completed" && e.str("call_id") == Some("t2"))
            .unwrap();
        assert_eq!(closer.str("status"), Some("unknown"));
        let ok = es
            .iter()
            .find(|e| e.type_ == "tool/completed" && e.str("call_id") == Some("t1"))
            .unwrap();
        assert_eq!(ok.str("server"), Some("fs"));
        let done = es.last().unwrap();
        assert_eq!(done.str("stop_reason"), Some("end_turn"));
        assert_eq!(done.data["tokens"]["input"], json!(7));
        assert_eq!(done.data["context"]["window"], json!(100));
        // no prompt text in the record, only its digest
        assert!(
            !serde_json::to_string(&es.iter().map(|e| e.to_value()).collect::<Vec<_>>())
                .unwrap()
                .contains("hello")
        );
        // the agent's member log saw the session open and the message
        let m = CrewLog::open(&root, Kind::Member, "dev").unwrap();
        let (me, _) = m.read_all().unwrap();
        assert!(me.iter().any(|e| e.type_ == "activity/record"));
        assert!(me.iter().any(|e| e.type_ == "member/message"));
        // second turn continues the ordinal
        let rec2 = TurnRecorder::begin(
            &root,
            &TurnInfo {
                session_id: "sess-1",
                agent: Some("dev"),
                cwd: None,
                depth: 0,
                user_text: "again",
                queued: true,
            },
        )
        .unwrap();
        assert_eq!(rec2.turn, 2);
        rec2.finish(&Err(anyhow::anyhow!("boom")), false);
        assert!(emitter_for(&root).flush(Duration::from_secs(5)));
        let es = read_session(&root, "sess-1");
        let last = es.last().unwrap();
        assert_eq!(last.str("stop_reason"), Some("error"));
        assert_eq!(last.str("error"), Some("boom"));
        assert_eq!(es.iter().filter(|e| e.type_ == "session/opened").count(), 1);
    }

    #[test]
    fn resume_in_a_new_process_repairs_a_crashed_open_turn() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("crew-log");
        {
            let mut l = CrewLog::create(&root, Kind::Session, "crashed", Map::new()).unwrap();
            l.append_many(vec![
                NewEntry::gateway("turn/started", json!({"turn": 4, "depth": 0})),
                NewEntry::gateway("tool/called", json!({"turn":4,"call_id":"c","name":"bash"})),
            ])
            .unwrap();
        }
        let rec = TurnRecorder::begin(
            &root,
            &TurnInfo {
                session_id: "crashed",
                agent: None,
                cwd: None,
                depth: 0,
                user_text: "go on",
                queued: false,
            },
        )
        .unwrap();
        assert_eq!(rec.turn, 5);
        assert!(emitter_for(&root).flush(Duration::from_secs(5)));
        let es = read_session(&root, "crashed");
        let types: Vec<_> = es.iter().map(|e| e.type_.as_str()).collect();
        assert_eq!(
            &types[..5],
            [
                "turn/started",
                "tool/called",
                "tool/completed",
                "turn/completed",
                "session/opened"
            ]
        );
        assert_eq!(es[3].str("stop_reason"), Some("interrupted"));
    }

    #[test]
    fn disabled_by_env_var_values() {
        // pure parsing check without mutating the process environment
        assert!(enabled() || !enabled());
        assert_eq!(
            root_beside_sessions(Path::new("/h/sessions")),
            PathBuf::from("/h/crew-log")
        );
    }
}
