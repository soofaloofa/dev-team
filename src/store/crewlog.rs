//! Crew log core: one append-only, writer-sequenced JSONL record per crew / session / member.
//!
//! Layout: `<root>/<kind dir>/<store name>/log.jsonl` (+ `.lock` file lock beside it, `.lease`
//! write-ownership lock). Line 1 is a header, every later line is an entry with a contiguous
//! `seq` starting at 1. A line is never rewritten: the only mutations are dropping an
//! unparseable torn tail on open and rolling back a failed append.
//! Retention: whole units are removed on session delete/purge and by the daily `crew-log-sweep`
//! (`sweep_expired`, claimed units skipped). Deferred versus the Python spec: segment rotation,
//! savepoints, chunked bodies.
use super::FileLock;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub const VERSION: u32 = 1;
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;
pub const MAX_REF_SPAN: u64 = 500;
const TAIL_WINDOW: u64 = 64 * 1024;

// ---------------------------------------------------------------------------------------------
// Errors

/// Every refusal carries a stable `code` (additive-only API surface).
#[derive(Debug, Clone, PartialEq)]
pub struct CrewLogError {
    pub code: &'static str,
    pub msg: String,
}

impl CrewLogError {
    pub fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            msg: msg.into(),
        }
    }
    /// Storage failure (as opposed to a refusal of the entry itself); worth retrying.
    pub fn is_transient(&self) -> bool {
        matches!(self.code, "io" | "indeterminate")
    }
}

impl std::fmt::Display for CrewLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.msg)
    }
}
impl std::error::Error for CrewLogError {}

pub type Res<T> = Result<T, CrewLogError>;

fn io(e: impl std::fmt::Display) -> CrewLogError {
    CrewLogError::new("io", e.to_string())
}

// ---------------------------------------------------------------------------------------------
// Kinds, envelope

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Crew,
    Session,
    Member,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Crew, Kind::Session, Kind::Member];
    pub fn dir(self) -> &'static str {
        match self {
            Kind::Crew => "crews",
            Kind::Session => "sessions",
            Kind::Member => "members",
        }
    }
    pub fn header_type(self) -> &'static str {
        match self {
            Kind::Crew => "crew",
            Kind::Session => "session",
            Kind::Member => "member",
        }
    }
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "crew" | "crews" => Some(Kind::Crew),
            "session" | "sessions" => Some(Kind::Session),
            "member" | "members" => Some(Kind::Member),
            _ => None,
        }
    }
    /// Type domains this kind of unit has events for.
    pub fn owned_domains(self) -> &'static [&'static str] {
        match self {
            Kind::Crew => &[
                "member", "activity", "slot", "patrol", "message", "crew", "item", "memory",
            ],
            Kind::Member => &["member", "activity", "slot", "patrol"],
            Kind::Session => &[
                "session",
                "turn",
                "step",
                "tool",
                "approval",
                "model",
                "compaction",
                "plan",
                "ledger",
                "object",
                "message",
                "request",
                "context",
                "background",
                "subagent",
                "write",
                "radar",
                "work",
                "panel",
                "dashboard",
                "card",
                "guide",
            ],
        }
    }
    fn fixed_sources(self) -> &'static [&'static str] {
        match self {
            Kind::Session => &["gateway", "acp"],
            Kind::Crew | Kind::Member => &["gateway", "dashboard", "patrol"],
        }
    }
    fn accepts_crew_guest(self) -> bool {
        self == Kind::Crew
    }
}

/// `<root>` of every crew log: `<home>/crew-log`.
pub fn default_root() -> PathBuf {
    crate::paths::home().join("crew-log")
}

/// Pointer into (a segment of) another unit's log. `to` absent means one line.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EntryRef {
    pub unit: String,
    pub id: String,
    pub from: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<u64>,
}

impl EntryRef {
    fn parse(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        Some(Self {
            unit: o.get("unit")?.as_str()?.to_string(),
            id: o.get("id")?.as_str()?.to_string(),
            from: o.get("from")?.as_u64()?,
            to: match o.get("to") {
                None | Some(Value::Null) => None,
                Some(t) => Some(t.as_u64()?),
            },
        })
    }
    fn span(&self) -> u64 {
        self.to.unwrap_or(self.from).saturating_sub(self.from) + 1
    }
}

/// An entry as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub type_: String,
    pub seq: u64,
    pub time: u64,
    pub src: String,
    pub thread: Option<u64>,
    pub ref_: Option<EntryRef>,
    pub ignorable: bool,
    pub data: Value,
}

impl Entry {
    pub fn parse(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        Some(Self {
            type_: o.get("type")?.as_str()?.to_string(),
            seq: o.get("seq")?.as_u64()?,
            time: o.get("time").and_then(Value::as_u64).unwrap_or(0),
            src: o
                .get("src")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            thread: o.get("thread").and_then(Value::as_u64),
            ref_: o.get("ref").and_then(EntryRef::parse),
            // Strict: a literal `true` only. Anything else reads as absent.
            ignorable: o.get("ignorable") == Some(&Value::Bool(true)),
            data: o.get("data").cloned().unwrap_or_else(|| json!({})),
        })
    }
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.type_));
        m.insert("seq".into(), json!(self.seq));
        m.insert("time".into(), json!(self.time));
        m.insert("src".into(), json!(self.src));
        if let Some(t) = self.thread {
            m.insert("thread".into(), json!(t));
        }
        if let Some(r) = &self.ref_ {
            m.insert("ref".into(), serde_json::to_value(r).unwrap_or(Value::Null));
        }
        if self.ignorable {
            m.insert("ignorable".into(), json!(true));
        }
        m.insert("data".into(), self.data.clone());
        Value::Object(m)
    }
    /// Convenience accessors over `data`.
    pub fn str(&self, k: &str) -> Option<&str> {
        self.data.get(k).and_then(Value::as_str)
    }
    pub fn u64(&self, k: &str) -> Option<u64> {
        self.data.get(k).and_then(Value::as_u64)
    }
    pub fn f64(&self, k: &str) -> Option<f64> {
        self.data.get(k).and_then(Value::as_f64)
    }
}

/// What a writer hands to `append`; `seq` and `time` are assigned by the log.
#[derive(Clone, Debug)]
pub struct NewEntry {
    pub type_: String,
    pub src: String,
    pub thread: Option<u64>,
    pub ref_: Option<EntryRef>,
    pub ignorable: bool,
    pub data: Value,
    pub time: Option<u64>,
}

impl NewEntry {
    pub fn new(type_: impl Into<String>, src: impl Into<String>, data: Value) -> Self {
        Self {
            type_: type_.into(),
            src: src.into(),
            thread: None,
            ref_: None,
            ignorable: false,
            data,
            time: None,
        }
    }
    pub fn gateway(type_: impl Into<String>, data: Value) -> Self {
        Self::new(type_, "gateway", data)
    }
    pub fn at(mut self, ms: u64) -> Self {
        self.time = Some(ms);
        self
    }
    pub fn ignorable(mut self) -> Self {
        self.ignorable = true;
        self
    }
    pub fn with_ref(mut self, r: EntryRef) -> Self {
        self.ref_ = Some(r);
        self
    }
    pub fn with_thread(mut self, t: u64) -> Self {
        self.thread = Some(t);
        self
    }
    /// Approximate size used for loss accounting.
    pub fn bytes(&self) -> usize {
        self.data.to_string().len() + self.type_.len() + self.src.len() + 48
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    pub kind: Kind,
    pub id: String,
    pub created_at: u64,
    /// Header fields beyond `type`, `version`, `id`, `createdAt` (agent, cwd, name, ...).
    pub extra: Map<String, Value>,
}

impl Header {
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.kind.header_type()));
        m.insert("version".into(), json!(VERSION));
        m.insert("id".into(), json!(self.id));
        m.insert("createdAt".into(), json!(self.created_at));
        for (k, v) in &self.extra {
            if !m.contains_key(k) {
                m.insert(k.clone(), v.clone());
            }
        }
        Value::Object(m)
    }
    fn parse(line: &[u8]) -> Res<Header> {
        let v: Value = serde_json::from_slice(line)
            .map_err(|e| CrewLogError::new("bad_header", format!("unreadable header: {e}")))?;
        let o = v
            .as_object()
            .ok_or_else(|| CrewLogError::new("bad_header", "header is not an object"))?;
        // Newer format is refused before anything else is judged.
        if let Some(ver) = o.get("version").and_then(Value::as_u64) {
            if ver > VERSION as u64 {
                return Err(CrewLogError::new(
                    "unsupported_version",
                    format!("log format v{ver} is newer than this build (v{VERSION}); upgrade. The file is not damaged"),
                ));
            }
        }
        let kind = o
            .get("type")
            .and_then(Value::as_str)
            .and_then(Kind::parse)
            .ok_or_else(|| CrewLogError::new("bad_header", "missing or unknown header type"))?;
        let id = o
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| CrewLogError::new("bad_header", "header has no id"))?
            .to_string();
        let created_at = o.get("createdAt").and_then(Value::as_u64).unwrap_or(0);
        let mut extra = Map::new();
        for (k, v) in o {
            if !matches!(k.as_str(), "type" | "version" | "id" | "createdAt") {
                extra.insert(k.clone(), v.clone());
            }
        }
        Ok(Header {
            kind,
            id,
            created_at,
            extra,
        })
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Paths and identity

/// Readable fold plus a digest of the exact id, so `Foo`/`foo` and `slack:1.2` all get safe,
/// distinct directory names.
pub fn store_name(id: &str) -> String {
    let fold: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let digest = hex::encode(Sha256::digest(id.as_bytes()));
    format!("{}-{}", fold.trim_matches('-'), &digest[..12])
}

fn check_id(id: &str) -> Res<()> {
    if id.is_empty() || id.len() > 512 || id.contains(['/', '\\', '\0']) {
        return Err(CrewLogError::new(
            "bad_id",
            "empty id or id with separator/NUL",
        ));
    }
    Ok(())
}

pub fn unit_dir(root: &Path, kind: Kind, id: &str) -> Res<PathBuf> {
    check_id(id)?;
    Ok(root.join(kind.dir()).join(store_name(id)))
}

fn log_path(dir: &Path) -> PathBuf {
    dir.join("log.jsonl")
}

fn private_dir(p: &Path) -> Res<()> {
    crate::filemode::ensure_private_dir(p).map_err(io)
}

// ---------------------------------------------------------------------------------------------
// Validation

fn ident(s: &str, allow_dot: bool, max: usize) -> bool {
    let mut cs = s.chars();
    match cs.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    s.len() <= max
        && cs.all(|c| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || c == '_'
                || c == '-'
                || (allow_dot && c == '.')
        })
}

fn guest_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `domain/action` or `app:<name>/action`. Returns (domain-or-"app:name", action).
fn split_type(t: &str) -> Res<(&str, &str)> {
    let bad = || CrewLogError::new("bad_type", format!("malformed type {t:?}"));
    let (dom, act) = t.split_once('/').ok_or_else(bad)?;
    if !ident(act, true, 64) {
        return Err(bad());
    }
    if let Some(app) = dom.strip_prefix("app:") {
        if !guest_name(app) {
            return Err(bad());
        }
    } else if !ident(dom, false, 32) {
        return Err(bad());
    }
    Ok((dom, act))
}

/// Check type ownership, src namespacing, data shape and ref bounds. `thread` and size are
/// checked at append time, where the tail is known.
pub fn validate(kind: Kind, e: &NewEntry) -> Res<()> {
    let (dom, _act) = split_type(&e.type_)?;
    let src = e.src.as_str();
    let src_ok = kind.fixed_sources().contains(&src)
        || src.strip_prefix("app:").map(guest_name).unwrap_or(false)
        || (kind.accepts_crew_guest()
            && src.strip_prefix("crew:").map(guest_name).unwrap_or(false));
    if !src_ok {
        return Err(CrewLogError::new(
            "bad_src",
            format!(
                "{:?} is not an emitter a {} log accepts",
                e.src,
                kind.header_type()
            ),
        ));
    }
    if dom.starts_with("app:") {
        // Guest namespace is judged instead of ownership.
        if src != dom {
            return Err(CrewLogError::new(
                "namespace_violation",
                format!("{src:?} may not write under {dom:?}"),
            ));
        }
        if kind == Kind::Session && !e.ignorable {
            return Err(CrewLogError::new(
                "namespace_violation",
                "an app guest writes only ignorable entries into a session log",
            ));
        }
    } else {
        if src.starts_with("app:") {
            return Err(CrewLogError::new(
                "namespace_violation",
                format!("{src:?} may write only under its own app: namespace"),
            ));
        }
        if !kind.owned_domains().contains(&dom) {
            return Err(CrewLogError::new(
                "event_type_not_owned",
                format!("a {} log has no {dom:?} events", kind.header_type()),
            ));
        }
    }
    let Some(obj) = e.data.as_object() else {
        return Err(CrewLogError::new("bad_data", "data must be a JSON object"));
    };
    for k in required_fields(&e.type_) {
        if !obj.contains_key(*k) {
            return Err(CrewLogError::new(
                "bad_data",
                format!("{} requires data.{k}", e.type_),
            ));
        }
    }
    if let Some(r) = &e.ref_ {
        if r.id.is_empty()
            || Kind::parse(&r.unit).is_none()
            || r.from == 0
            || r.to.map(|t| t < r.from).unwrap_or(false)
            || r.span() > MAX_REF_SPAN
        {
            return Err(CrewLogError::new("bad_ref", "malformed or oversized ref"));
        }
    }
    Ok(())
}

/// Per-type required `data` keys (the registry's declarations).
pub fn required_fields(t: &str) -> &'static [&'static str] {
    match t {
        "turn/started" | "turn/completed" | "turn/refused" => &["turn"],
        "tool/called" | "tool/completed" => &["turn", "call_id", "name"],
        "approval/requested" => &["turn", "approval_id"],
        "approval/decided" => &["turn", "approval_id", "decision"],
        "subagent/spawned" | "subagent/completed" | "subagent/failed" | "subagent/steered"
        | "subagent/dismissed" => &["agent_id"],
        "session/closed" => &["reason"],
        "write/dropped" => &["dropped_count", "dropped_bytes"],
        "crew/dispatch" => &["item", "target"],
        _ => &[],
    }
}

// ---------------------------------------------------------------------------------------------
// Reading

/// Parse a log file's bytes. Only a complete line, or a trailing record that parses (it lost
/// only its newline), is read; a damaged interior line costs that line alone. Returns the
/// header line, entries and the damaged-line count.
fn parse_log(bytes: &[u8]) -> (Option<&[u8]>, Vec<Entry>, usize) {
    let mut entries = Vec::new();
    let mut damaged = 0;
    let mut header = None;
    let mut first = true;
    let mut rest = bytes;
    while !rest.is_empty() {
        let (line, terminated, next) = match rest.iter().position(|b| *b == b'\n') {
            Some(i) => (&rest[..i], true, &rest[i + 1..]),
            None => (rest, false, &rest[rest.len()..]),
        };
        rest = next;
        if first {
            if !terminated {
                break;
            }
            header = Some(line);
            first = false;
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_ENTRY_BYTES {
            damaged += 1;
            continue;
        }
        match serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|v| Entry::parse(&v))
        {
            Some(e) => entries.push(e),
            // An unparseable unterminated tail is a torn append, not interior damage.
            None if !terminated => {}
            None => damaged += 1,
        }
    }
    (header, entries, damaged)
}

/// Highest entry `seq` using a bounded tail window (0 when there are no entries).
fn tail_seq(path: &Path) -> Res<u64> {
    let mut f = File::open(path).map_err(io)?;
    let len = f.metadata().map_err(io)?.len();
    let mut win = TAIL_WINDOW;
    loop {
        let start = len.saturating_sub(win);
        f.seek(SeekFrom::Start(start)).map_err(io)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(io)?;
        let mut slice: &[u8] = &buf;
        if start > 0 {
            match slice.iter().position(|b| *b == b'\n') {
                Some(i) => slice = &slice[i + 1..],
                None => {
                    win *= 2;
                    continue;
                }
            }
        }
        for line in slice.rsplit(|b| *b == b'\n') {
            if let Some(e) = serde_json::from_slice::<Value>(line)
                .ok()
                .and_then(|v| Entry::parse(&v))
            {
                return Ok(e.seq);
            }
        }
        if start == 0 {
            return Ok(0);
        }
        win *= 2;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub entries: Vec<Entry>,
    /// `seq` to pass as `after` for the next page; `None` when exhausted.
    pub next: Option<u64>,
    pub tail: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Gone,
    Corrupt,
    /// Reserved: set when segment retention removes the head of a span.
    Pruned,
}

#[derive(Debug, Clone)]
pub struct Resolution {
    pub status: Status,
    pub entries: Vec<Entry>,
}

// ---------------------------------------------------------------------------------------------
// Handle

static LEASES: OnceLock<Mutex<HashMap<PathBuf, Weak<File>>>> = OnceLock::new();

pub struct CrewLog {
    pub header: Header,
    dir: PathBuf,
    path: PathBuf,
    lease: Option<Arc<File>>,
}

impl std::fmt::Debug for CrewLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CrewLog({:?}:{})", self.header.kind, self.header.id)
    }
}

impl CrewLog {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn kind(&self) -> Kind {
        self.header.kind
    }
    pub fn id(&self) -> &str {
        &self.header.id
    }

    /// A zero-byte file reads as absent.
    pub fn exists(root: &Path, kind: Kind, id: &str) -> bool {
        unit_dir(root, kind, id)
            .map(|d| {
                fs::metadata(log_path(&d))
                    .map(|m| m.len() > 0)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// Publish a new unit's header atomically. `already_exists` when it has one.
    pub fn create(root: &Path, kind: Kind, id: &str, extra: Map<String, Value>) -> Res<CrewLog> {
        let dir = unit_dir(root, kind, id)?;
        private_dir(&dir)?;
        let path = log_path(&dir);
        let _g = FileLock::acquire(&path).map_err(io)?;
        if fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
            return Err(CrewLogError::new("already_exists", id));
        }
        let header = Header {
            kind,
            id: id.to_string(),
            created_at: now_ms(),
            extra,
        };
        let mut line = serde_json::to_string(&header.to_value()).map_err(io)?;
        line.push('\n');
        super::atomic_write(&path, line.as_bytes()).map_err(io)?;
        Ok(CrewLog {
            header,
            dir,
            path,
            lease: None,
        })
    }

    /// Open an existing unit, dropping an unparseable torn tail and proving the header.
    pub fn open(root: &Path, kind: Kind, id: &str) -> Res<CrewLog> {
        let dir = unit_dir(root, kind, id)?;
        let path = log_path(&dir);
        if !CrewLog::exists(root, kind, id) {
            return Err(CrewLogError::new("not_found", id));
        }
        let _g = FileLock::acquire(&path).map_err(io)?;
        let bytes = fs::read(&path).map_err(io)?;
        let nl = bytes
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(|| CrewLogError::new("bad_header", "header line is unterminated"))?;
        let header = Header::parse(&bytes[..nl])?;
        if header.kind != kind || header.id != id {
            return Err(CrewLogError::new(
                "bad_header",
                format!(
                    "header names {:?}/{} not {:?}/{id}",
                    header.kind, header.id, kind
                ),
            ));
        }
        // Torn tail: bytes after the last newline. A parseable one lost only its newline and
        // stays (readers and `tail_seq` count it; the next append re-supplies the separator).
        let last_nl = bytes.iter().rposition(|b| *b == b'\n').unwrap_or(nl);
        let tail = &bytes[last_nl + 1..];
        if !tail.is_empty()
            && serde_json::from_slice::<Value>(tail)
                .ok()
                .and_then(|v| Entry::parse(&v))
                .is_none()
        {
            let f = OpenOptions::new().write(true).open(&path).map_err(io)?;
            f.set_len((last_nl + 1) as u64).map_err(io)?;
            f.sync_all().map_err(io)?;
        }
        Ok(CrewLog {
            header,
            dir,
            path,
            lease: None,
        })
    }

    pub fn open_or_create(
        root: &Path,
        kind: Kind,
        id: &str,
        extra: Map<String, Value>,
    ) -> Res<CrewLog> {
        match CrewLog::open(root, kind, id) {
            Err(e) if e.code == "not_found" => match CrewLog::create(root, kind, id, extra) {
                Err(e) if e.code == "already_exists" => CrewLog::open(root, kind, id),
                r => r,
            },
            r => r,
        }
    }

    /// Existing units of a kind (header read only). Directories whose header does not fold
    /// back to their own name are skipped.
    pub fn list_units(root: &Path, kind: Kind) -> Vec<Header> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(root.join(kind.dir())) else {
            return out;
        };
        for ent in rd.flatten() {
            let Ok(f) = File::open(log_path(&ent.path())) else {
                continue;
            };
            let mut buf = Vec::new();
            let _ = f.take(MAX_ENTRY_BYTES as u64).read_to_end(&mut buf);
            let Some(nl) = buf.iter().position(|b| *b == b'\n') else {
                continue;
            };
            let Ok(h) = Header::parse(&buf[..nl]) else {
                continue;
            };
            if h.kind == kind && store_name(&h.id) == ent.file_name().to_string_lossy() {
                out.push(h);
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        out
    }

    // ----- reads

    fn snapshot(&self) -> Res<Vec<u8>> {
        let _g = FileLock::acquire(&self.path).map_err(io)?;
        fs::read(&self.path).map_err(io)
    }

    /// All entries plus the count of damaged (skipped) lines.
    pub fn read_all(&self) -> Res<(Vec<Entry>, usize)> {
        let bytes = self.snapshot()?;
        let (_, entries, damaged) = parse_log(&bytes);
        Ok((entries, damaged))
    }

    /// Entries with `seq >= from`. With `known`, an unknown type is skipped when the writer
    /// marked it `ignorable` and is `unknown_entry_type` otherwise.
    pub fn iter_from(&self, from: u64, known: Option<&HashSet<&str>>) -> Res<Vec<Entry>> {
        let (all, _) = self.read_all()?;
        let mut out = Vec::new();
        for e in all {
            if e.seq < from {
                continue;
            }
            if let Some(k) = known {
                if !k.contains(e.type_.as_str()) {
                    if e.ignorable {
                        continue;
                    }
                    return Err(CrewLogError::new(
                        "unknown_entry_type",
                        format!("seq {}: {}", e.seq, e.type_),
                    ));
                }
            }
            out.push(e);
        }
        Ok(out)
    }

    /// Forward page of entries with `seq > after`.
    pub fn page(&self, after: u64, limit: usize) -> Res<Page> {
        let (all, _) = self.read_all()?;
        let tail = all.last().map(|e| e.seq).unwrap_or(0);
        let entries: Vec<Entry> = all
            .into_iter()
            .filter(|e| e.seq > after)
            .take(limit.max(1))
            .collect();
        let next = entries.last().map(|e| e.seq).filter(|s| *s < tail);
        Ok(Page {
            entries,
            next,
            tail,
        })
    }

    pub fn tail_seq(&self) -> Res<u64> {
        let _g = FileLock::acquire(&self.path).map_err(io)?;
        tail_seq(&self.path)
    }

    /// Read the span a `ref` cites. `gone`: no such unit; `corrupt`: span reads short.
    pub fn resolve(root: &Path, r: &EntryRef) -> Resolution {
        let gone = Resolution {
            status: Status::Gone,
            entries: vec![],
        };
        let Some(kind) = Kind::parse(&r.unit) else {
            return gone;
        };
        let Ok(log) = CrewLog::open(root, kind, &r.id) else {
            return gone;
        };
        let to = r.to.unwrap_or(r.from);
        let Ok((all, _)) = log.read_all() else {
            return gone;
        };
        let entries: Vec<Entry> = all
            .into_iter()
            .filter(|e| e.seq >= r.from && e.seq <= to)
            .collect();
        let status = if to >= r.from && entries.len() as u64 == to - r.from + 1 {
            Status::Ok
        } else {
            Status::Corrupt
        };
        Resolution { status, entries }
    }

    // ----- ownership

    /// Take (or share, in-process) the unit's write lease. Never waits.
    pub fn claim(&mut self) -> Res<()> {
        if self.lease.is_some() {
            return Ok(());
        }
        let p = self.dir.join(".lease");
        let mut reg = LEASES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(a) = reg.get(&p).and_then(Weak::upgrade) {
            self.lease = Some(a);
            return Ok(());
        }
        let f = crate::filemode::private_options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)
            .map_err(io)?;
        // A few short retries: a sibling thread's fork() can briefly hold a duplicate of a
        // just-released descriptor (flock belongs to the open file description), which is not
        // a real owner.
        let mut attempt = 0;
        let locked = loop {
            match f.try_lock() {
                Err(std::fs::TryLockError::WouldBlock) if attempt < 4 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                r => break r,
            }
        };
        match locked {
            Ok(()) => {
                let a = Arc::new(f);
                reg.insert(p, Arc::downgrade(&a));
                self.lease = Some(a);
                Ok(())
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(CrewLogError::new(
                "already_owned",
                "another process owns this log's write lease",
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(io(e)),
        }
    }

    /// Give the lease up now (a service retiring).
    pub fn release_ownership(&mut self) {
        self.lease = None;
    }

    // ----- writes

    pub fn append(&mut self, e: NewEntry) -> Res<Entry> {
        let mut v = self
            .commit(vec![e], None)?
            .ok_or_else(|| CrewLogError::new("declined", "tail moved"))?;
        v.pop()
            .ok_or_else(|| CrewLogError::new("io", "empty append"))
    }

    /// Several entries as one contiguous seq run, one write, one fsync.
    pub fn append_many(&mut self, es: Vec<NewEntry>) -> Res<Vec<Entry>> {
        if es.is_empty() {
            return Ok(vec![]);
        }
        self.commit(es, None)?
            .ok_or_else(|| CrewLogError::new("declined", "tail moved"))
    }

    /// Write only while the tail is still at or below `max_tail_seq` (the seq the caller's
    /// decision was made against). `Ok(None)` is the declined outcome; nothing is written.
    pub fn append_if(&mut self, e: NewEntry, max_tail_seq: u64) -> Res<Option<Entry>> {
        Ok(self
            .commit(vec![e], Some(max_tail_seq))?
            .and_then(|mut v| v.pop()))
    }

    fn commit(&mut self, es: Vec<NewEntry>, max_tail: Option<u64>) -> Res<Option<Vec<Entry>>> {
        // Format refusals first: decided before any byte or lease is touched.
        for e in &es {
            validate(self.header.kind, e)?;
        }
        self.claim()?;
        let _g = FileLock::acquire(&self.path).map_err(io)?;
        let tail = tail_seq(&self.path)?;
        if let Some(m) = max_tail {
            if tail > m {
                return Ok(None);
            }
        }
        let mut stored = Vec::with_capacity(es.len());
        let mut buf = Vec::new();
        let now = now_ms();
        let mut anchors: Option<HashSet<u64>> = None;
        for (i, e) in es.into_iter().enumerate() {
            let seq = tail + 1 + i as u64;
            if let Some(t) = e.thread {
                if t == 0 || t >= seq {
                    return Err(CrewLogError::new(
                        "bad_thread",
                        format!("thread {t} is not an earlier seq than {seq}"),
                    ));
                }
                if t <= tail {
                    if anchors.is_none() {
                        let bytes = fs::read(&self.path).map_err(io)?;
                        let (_, ents, _) = parse_log(&bytes);
                        anchors = Some(ents.into_iter().map(|e| e.seq).collect());
                    }
                    if !anchors.as_ref().map(|a| a.contains(&t)).unwrap_or(false) {
                        return Err(CrewLogError::new("bad_thread", format!("no entry {t}")));
                    }
                }
            }
            let ent = Entry {
                type_: e.type_,
                seq,
                time: e.time.unwrap_or(now),
                src: e.src,
                thread: e.thread,
                ref_: e.ref_,
                ignorable: e.ignorable,
                data: e.data,
            };
            let mut line = serde_json::to_vec(&ent.to_value()).map_err(io)?;
            if line.len() + 1 > MAX_ENTRY_BYTES {
                return Err(CrewLogError::new(
                    "entry_too_large",
                    format!("{} bytes (cap {MAX_ENTRY_BYTES})", line.len() + 1),
                ));
            }
            line.push(b'\n');
            buf.extend_from_slice(&line);
            stored.push(ent);
        }
        let mut f = if crate::filemode::in_home(&self.path) {
            crate::filemode::open_append_private(&self.path)
        } else {
            OpenOptions::new().append(true).open(&self.path)
        }
        .map_err(io)?;
        let prev = f.metadata().map_err(io)?.len();
        if prev > 0 && !ends_with_newline(&self.path, prev) {
            buf.insert(0, b'\n');
        }
        let res = f.write_all(&buf).and_then(|_| f.sync_data());
        if let Err(e) = res {
            // Roll back so the failure is definite: whole and synced, or gone.
            return Err(match f.set_len(prev).and_then(|_| f.sync_all()) {
                Ok(()) => io(e),
                Err(r) => CrewLogError::new(
                    "indeterminate",
                    format!("append failed ({e}) and rollback failed ({r})"),
                ),
            });
        }
        Ok(Some(stored))
    }

    // ----- repair

    /// Close what an interrupted session writer left open: unmatched approvals and tool calls
    /// inside the open turn, (optionally) unmatched subagents across the file, then
    /// `turn/completed {interrupted}`. Returns the number of closers appended. Deterministic:
    /// every closer reuses the last real entry's time; a second repair adds nothing.
    /// `close_children` must only be set when the caller's live registry proves no child is
    /// still running.
    pub fn repair_interrupted_turn(&mut self, close_children: bool) -> Res<usize> {
        if self.header.kind != Kind::Session {
            return Ok(0);
        }
        self.claim()?;
        let (entries, damaged) = self.read_all()?;
        if damaged > 0 {
            return Err(CrewLogError::new(
                "damaged",
                format!("{damaged} unreadable record(s); refusing to fabricate closers"),
            ));
        }
        let Some(last) = entries.last() else {
            return Ok(0);
        };
        let time = last.time;
        let mut open: Option<(u64, Option<u64>, u64)> = None; // (turn, attempt, depth)
        let mut approvals: Vec<String> = vec![];
        let mut calls: Vec<(String, String)> = vec![];
        let mut kids: Vec<String> = vec![];
        for e in &entries {
            match e.type_.as_str() {
                "turn/started" => {
                    open = Some((
                        e.u64("turn").unwrap_or(0),
                        e.u64("attempt"),
                        e.u64("depth").unwrap_or(0),
                    ));
                    approvals.clear();
                    calls.clear();
                }
                "turn/completed" | "turn/refused" => {
                    open = None;
                    approvals.clear();
                    calls.clear();
                }
                "approval/requested" if open.is_some() => {
                    if let Some(a) = e.str("approval_id") {
                        approvals.push(a.to_string());
                    }
                }
                "approval/decided" => {
                    if let Some(a) = e.str("approval_id") {
                        approvals.retain(|x| x != a);
                    }
                }
                "tool/called" if open.is_some() => {
                    if let Some(c) = e.str("call_id") {
                        calls.push((c.to_string(), e.str("name").unwrap_or("").to_string()));
                    }
                }
                "tool/completed" => {
                    if let Some(c) = e.str("call_id") {
                        calls.retain(|(x, _)| x != c);
                    }
                }
                "subagent/spawned" => {
                    if let Some(a) = e.str("agent_id") {
                        kids.push(a.to_string());
                    }
                }
                "subagent/completed" | "subagent/failed" => {
                    if let Some(a) = e.str("agent_id") {
                        kids.retain(|x| x != a);
                    }
                }
                _ => {}
            }
        }
        let mut out: Vec<NewEntry> = vec![];
        let g = |t: &str, d: Value| NewEntry::gateway(t, d).at(time);
        if let Some((turn, _, _)) = open {
            for a in &approvals {
                out.push(g(
                    "approval/decided",
                    json!({"turn": turn, "approval_id": a, "decision": "unknown"}),
                ));
            }
            for (c, n) in &calls {
                out.push(g(
                    "tool/completed",
                    json!({"turn": turn, "call_id": c, "name": n, "status": "unknown"}),
                ));
            }
        }
        if close_children {
            for k in &kids {
                out.push(g(
                    "subagent/failed",
                    json!({"agent_id": k, "outcome": "unknown"}),
                ));
            }
        }
        if let Some((turn, attempt, depth)) = open {
            let mut d = json!({"turn": turn, "depth": depth, "stop_reason": "interrupted"});
            if let Some(a) = attempt {
                d["attempt"] = json!(a);
            }
            out.push(g("turn/completed", d));
        }
        let n = out.len();
        if n > 0 {
            self.append_many(out)?;
        }
        Ok(n)
    }

    /// Remove a whole unit. Refused (`already_owned`) while another process writes it.
    pub fn remove_unit(root: &Path, kind: Kind, id: &str) -> Res<bool> {
        let dir = unit_dir(root, kind, id)?;
        if !dir.exists() {
            return Ok(false);
        }
        let mut h = match CrewLog::open(root, kind, id) {
            Ok(h) => h,
            Err(e) if e.code == "not_found" => {
                let _ = fs::remove_dir_all(&dir);
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        h.claim()?;
        drop(h);
        fs::remove_dir_all(&dir).map_err(io)?;
        Ok(true)
    }
}

/// Delete the crew-log unit of a permanently deleted session (best effort; a unit another
/// process is writing is left for the sweep).
pub fn purge_session(id: &str) {
    let root = default_root();
    if root.join(Kind::Session.dir()).is_dir() {
        let _ = CrewLog::remove_unit(&root, Kind::Session, id);
    }
}

/// Remove whole units of `kind` whose log was last written more than `days` ago. A unit with a
/// live owner (`already_owned`) is skipped. Returns how many were removed. `days <= 0` = keep.
pub fn sweep_expired(root: &Path, kind: Kind, days: i64) -> usize {
    if days <= 0 {
        return 0;
    }
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(days as u64 * 86_400));
    let Some(cutoff) = cutoff else { return 0 };
    let mut n = 0;
    for h in CrewLog::list_units(root, kind) {
        let Ok(dir) = unit_dir(root, kind, &h.id) else {
            continue;
        };
        let Ok(modified) = fs::metadata(log_path(&dir)).and_then(|m| m.modified()) else {
            continue;
        };
        if modified < cutoff && matches!(CrewLog::remove_unit(root, kind, &h.id), Ok(true)) {
            n += 1;
        }
    }
    n
}

fn ends_with_newline(path: &Path, len: u64) -> bool {
    let Ok(mut f) = File::open(path) else {
        return true;
    };
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(len - 1)).is_ok() && f.read_exact(&mut b).is_ok() && b[0] == b'\n'
}

/// Hex sha256 and byte length of a JSON payload ("same args as last time", "how large").
pub fn digest(v: &Value) -> (String, usize) {
    digest_str(&v.to_string())
}
pub fn digest_str(s: &str) -> (String, usize) {
    (hex::encode(Sha256::digest(s.as_bytes())), s.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }
    fn sess(root: &Path, id: &str) -> CrewLog {
        CrewLog::create(root, Kind::Session, id, Map::new()).unwrap()
    }
    fn ne(t: &str, d: Value) -> NewEntry {
        NewEntry::gateway(t, d)
    }

    #[test]
    fn create_append_seq_contiguous_and_reopen() {
        let d = tmp();
        let mut l = sess(d.path(), "slack:1712.5");
        assert!(CrewLog::exists(d.path(), Kind::Session, "slack:1712.5"));
        assert_eq!(
            l.append(ne("turn/started", json!({"turn": 1})))
                .unwrap()
                .seq,
            1
        );
        assert_eq!(
            l.append(ne("turn/completed", json!({"turn": 1})))
                .unwrap()
                .seq,
            2
        );
        let mut l2 = CrewLog::open(d.path(), Kind::Session, "slack:1712.5").unwrap();
        assert_eq!(
            l2.append(ne("session/closed", json!({"reason": "x"})))
                .unwrap()
                .seq,
            3
        );
        let (all, bad) = l2.read_all().unwrap();
        assert_eq!((all.len(), bad), (3, 0));
        assert_eq!(l2.tail_seq().unwrap(), 3);
        assert!(matches!(
            CrewLog::create(d.path(), Kind::Session, "slack:1712.5", Map::new()),
            Err(e) if e.code == "already_exists"
        ));
    }

    #[test]
    fn store_name_is_case_distinct_and_separator_safe() {
        assert_ne!(store_name("Foo"), store_name("foo"));
        assert!(!store_name("a:b/c").contains(['/', ':']));
        let d = tmp();
        assert_eq!(
            unit_dir(d.path(), Kind::Crew, "a/b").unwrap_err().code,
            "bad_id"
        );
    }

    #[test]
    fn ownership_namespacing_and_data_rules() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        let code = |r: Res<Entry>| r.unwrap_err().code;
        assert_eq!(
            code(l.append(ne("crew/report", json!({})))),
            "event_type_not_owned"
        );
        assert_eq!(
            code(l.append(NewEntry::new("turn/started", "patrol", json!({"turn":1})))),
            "bad_src"
        );
        assert_eq!(code(l.append(ne("turn/started", json!({})))), "bad_data");
        assert_eq!(
            code(l.append(ne("Turn/started", json!({"turn":1})))),
            "bad_type"
        );
        assert_eq!(
            code(l.append(ne("turn/started\n", json!({"turn":1})))),
            "bad_type"
        );
        assert_eq!(code(l.append(ne("crew:x/report", json!({})))), "bad_type");
        assert_eq!(code(l.append(ne("turn/started", json!([1])))), "bad_data");
        assert_eq!(
            code(l.append(NewEntry::new("app:b/x", "app:a", json!({})).ignorable())),
            "namespace_violation"
        );
        assert_eq!(
            code(l.append(NewEntry::new("app:a/x", "app:a", json!({})))),
            "namespace_violation"
        );
        l.append(NewEntry::new("app:a/x", "app:a", json!({})).ignorable())
            .unwrap();
        // crew kind takes crew:<name> guests, member does not
        let mut c = CrewLog::create(d.path(), Kind::Crew, "qa", Map::new()).unwrap();
        c.append(NewEntry::new(
            "crew/report",
            "crew:qa",
            json!({"item": "x"}),
        ))
        .unwrap();
        let mut m = CrewLog::create(d.path(), Kind::Member, "qa", Map::new()).unwrap();
        assert_eq!(
            m.append(NewEntry::new("member/config", "crew:qa", json!({})))
                .unwrap_err()
                .code,
            "bad_src"
        );
        // refusals wrote nothing
        assert_eq!(l.read_all().unwrap().0.len(), 1);
    }

    #[test]
    fn thread_ref_and_size_caps_refuse_without_writing() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        let before = fs::read(l.path()).unwrap();
        assert_eq!(
            l.append(ne("turn/completed", json!({"turn":1})).with_thread(9))
                .unwrap_err()
                .code,
            "bad_thread"
        );
        let big = "x".repeat(MAX_ENTRY_BYTES);
        assert_eq!(
            l.append(ne("message/sent", json!({"text": big})))
                .unwrap_err()
                .code,
            "entry_too_large"
        );
        let r = EntryRef {
            unit: "session".into(),
            id: "o".into(),
            from: 1,
            to: Some(1 + MAX_REF_SPAN),
        };
        assert_eq!(
            l.append(ne("message/sent", json!({})).with_ref(r))
                .unwrap_err()
                .code,
            "bad_ref"
        );
        assert_eq!(fs::read(l.path()).unwrap(), before);
        let r = EntryRef {
            unit: "session".into(),
            id: "o".into(),
            from: 1,
            to: None,
        };
        let e = l
            .append(
                ne("message/sent", json!({}))
                    .with_thread(1)
                    .with_ref(r.clone()),
            )
            .unwrap();
        assert_eq!((e.thread, e.ref_), (Some(1), Some(r)));
    }

    #[test]
    fn torn_tail_is_dropped_and_parseable_tail_keeps_record() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        let p = l.path().to_path_buf();
        drop(l);
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(br#"{"type":"turn/comp"#).unwrap();
        drop(f);
        let mut l = CrewLog::open(d.path(), Kind::Session, "s").unwrap();
        assert_eq!(fs::read(&p).unwrap().last(), Some(&b'\n'));
        assert_eq!(
            l.append(ne("turn/completed", json!({"turn":1})))
                .unwrap()
                .seq,
            2
        );
        // a complete record that lost its newline survives; the next append supplies it
        let rec = serde_json::to_string(&json!({"type":"message/sent","seq":3,"time":1,
            "src":"gateway","data":{}}))
        .unwrap();
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(rec.as_bytes()).unwrap();
        drop(f);
        let mut l = CrewLog::open(d.path(), Kind::Session, "s").unwrap();
        assert_eq!(l.tail_seq().unwrap(), 3);
        let e = l.append(ne("message/sent", json!({}))).unwrap();
        assert_eq!(e.seq, 4);
        let (all, bad) = l.read_all().unwrap();
        assert_eq!((all.len(), bad), (4, 0));
    }

    #[test]
    fn damaged_interior_line_costs_one_line_and_header_damage_is_fatal() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        l.append(ne("turn/completed", json!({"turn": 1}))).unwrap();
        let p = l.path().to_path_buf();
        let s = fs::read_to_string(&p).unwrap();
        let mut lines: Vec<&str> = s.lines().collect();
        lines.insert(2, "{not json");
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        let (e, bad) = l.read_all().unwrap();
        assert_eq!((e.len(), bad), (2, 1));
        fs::write(
            &p,
            "{\"type\":\"session\",\"version\":9,\"id\":\"s\",\"createdAt\":1}\n",
        )
        .unwrap();
        assert_eq!(
            CrewLog::open(d.path(), Kind::Session, "s")
                .unwrap_err()
                .code,
            "unsupported_version"
        );
        fs::write(&p, "garbage\n").unwrap();
        assert_eq!(
            CrewLog::open(d.path(), Kind::Session, "s")
                .unwrap_err()
                .code,
            "bad_header"
        );
    }

    #[test]
    fn unknown_type_gate_and_ignorable_marker() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        l.append(ne("plan/updated", json!({})).ignorable()).unwrap();
        let known: HashSet<&str> = ["turn/started"].into();
        assert_eq!(l.iter_from(1, Some(&known)).unwrap().len(), 1);
        l.append(ne("plan/updated", json!({}))).unwrap();
        assert_eq!(
            l.iter_from(1, Some(&known)).unwrap_err().code,
            "unknown_entry_type"
        );
        assert_eq!(l.iter_from(1, None).unwrap().len(), 3);
        let v = json!({"type":"x/y","seq":1,"ignorable":"yes","data":{}});
        assert!(!Entry::parse(&v).unwrap().ignorable);
    }

    #[test]
    fn lease_refuses_second_owner_but_is_shared_in_process() {
        let d = tmp();
        let mut a = sess(d.path(), "s");
        a.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        let mut b = CrewLog::open(d.path(), Kind::Session, "s").unwrap();
        b.append(ne("turn/completed", json!({"turn": 1}))).unwrap();
        drop((a, b));
        let lease = d
            .path()
            .join(Kind::Session.dir())
            .join(store_name("s"))
            .join(".lease");
        let foreign = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lease)
            .unwrap();
        foreign.lock().unwrap();
        let mut c = CrewLog::open(d.path(), Kind::Session, "s").unwrap();
        assert_eq!(
            c.append(ne("session/closed", json!({"reason":"r"})))
                .unwrap_err()
                .code,
            "already_owned"
        );
        assert_eq!(c.read_all().unwrap().0.len(), 2);
        drop(foreign);
        c.append(ne("session/closed", json!({"reason":"r"})))
            .unwrap();
    }

    #[test]
    fn append_if_declines_when_tail_moved() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        assert!(l
            .append_if(ne("turn/completed", json!({"turn":1})), 1)
            .unwrap()
            .is_some());
        assert!(l
            .append_if(ne("session/closed", json!({"reason":"r"})), 1)
            .unwrap()
            .is_none());
        assert_eq!(l.tail_seq().unwrap(), 2);
    }

    #[test]
    fn append_many_is_one_contiguous_run_with_in_run_thread() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        let es = l
            .append_many(vec![
                ne("turn/started", json!({"turn": 1})),
                ne("message/sent", json!({})).with_thread(1),
            ])
            .unwrap();
        assert_eq!(es.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[cfg(unix)]
    #[test]
    fn failed_append_leaves_file_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append(ne("turn/started", json!({"turn": 1}))).unwrap();
        let p = l.path().to_path_buf();
        let before = fs::read(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o400)).unwrap();
        let r = l.append(ne("turn/completed", json!({"turn":1})));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        // (root can write through 0400; either way the file is whole)
        if let Err(e) = r {
            assert!(e.is_transient());
            assert_eq!(fs::read(&p).unwrap(), before);
        }
    }

    #[test]
    fn repair_closes_open_turn_deterministically() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append_many(vec![
            ne("turn/started", json!({"turn": 1, "depth": 0})).at(1000),
            ne(
                "tool/called",
                json!({"turn":1,"call_id":"c1","name":"bash"}),
            )
            .at(1001),
            ne(
                "tool/called",
                json!({"turn":1,"call_id":"c2","name":"read"}),
            )
            .at(1002),
            ne(
                "tool/completed",
                json!({"turn":1,"call_id":"c2","name":"read","status":"ok"}),
            )
            .at(1003),
            ne("approval/requested", json!({"turn":1,"approval_id":"a1"})).at(1004),
            ne("subagent/spawned", json!({"agent_id":"k1"})).at(1005),
        ])
        .unwrap();
        assert_eq!(l.repair_interrupted_turn(false).unwrap(), 3);
        let (e, _) = l.read_all().unwrap();
        let tail: Vec<_> = e[6..].iter().map(|x| x.type_.as_str()).collect();
        assert_eq!(
            tail,
            ["approval/decided", "tool/completed", "turn/completed"]
        );
        assert!(e[6..].iter().all(|x| x.time == 1005));
        assert_eq!(e[8].str("stop_reason"), Some("interrupted"));
        assert_eq!(l.repair_interrupted_turn(false).unwrap(), 0);
        assert_eq!(l.repair_interrupted_turn(true).unwrap(), 1);
        let (e, _) = l.read_all().unwrap();
        assert_eq!(e.last().unwrap().str("outcome"), Some("unknown"));
        let p = l.path().to_path_buf();
        let mut s = fs::read_to_string(&p).unwrap();
        s.push_str("{bad\n");
        fs::write(&p, s).unwrap();
        assert_eq!(l.repair_interrupted_turn(true).unwrap_err().code, "damaged");
    }

    #[test]
    fn resolve_outcomes() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        l.append_many(
            (1..=5)
                .map(|i| ne("turn/started", json!({"turn": i})))
                .collect(),
        )
        .unwrap();
        let r = |id: &str, from, to| EntryRef {
            unit: "session".into(),
            id: id.into(),
            from,
            to,
        };
        let ok = CrewLog::resolve(d.path(), &r("s", 2, Some(4)));
        assert_eq!((ok.status, ok.entries.len()), (Status::Ok, 3));
        assert_eq!(
            CrewLog::resolve(d.path(), &r("nope", 1, None)).status,
            Status::Gone
        );
        assert_eq!(
            CrewLog::resolve(d.path(), &r("s", 4, Some(9))).status,
            Status::Corrupt
        );
    }

    #[test]
    fn list_units_remove_and_page() {
        let d = tmp();
        sess(d.path(), "a");
        let mut b = sess(d.path(), "b");
        b.append_many(
            (1..=7)
                .map(|i| ne("turn/started", json!({"turn": i})))
                .collect(),
        )
        .unwrap();
        let ids: Vec<_> = CrewLog::list_units(d.path(), Kind::Session)
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, ["a", "b"]);
        let p1 = b.page(0, 3).unwrap();
        assert_eq!((p1.entries.len(), p1.next, p1.tail), (3, Some(3), 7));
        let p3 = b.page(6, 3).unwrap();
        assert_eq!((p3.entries.len(), p3.next), (1, None));
        drop(b);
        assert!(CrewLog::remove_unit(d.path(), Kind::Session, "b").unwrap());
        assert!(!CrewLog::exists(d.path(), Kind::Session, "b"));
        assert!(!CrewLog::remove_unit(d.path(), Kind::Session, "b").unwrap());
    }

    #[test]
    fn tail_seq_window_handles_long_lines() {
        let d = tmp();
        let mut l = sess(d.path(), "s");
        let filler = "y".repeat(30_000);
        for i in 1..=8 {
            l.append(ne("message/sent", json!({"text": filler, "n": i})))
                .unwrap();
        }
        assert_eq!(l.tail_seq().unwrap(), 8);
    }

    #[test]
    fn sweep_removes_only_expired_unclaimed_units() {
        let d = tmp();
        let mut old = sess(d.path(), "old");
        old.append(ne("session/opened", json!({}))).ok();
        let _ = sess(d.path(), "new");
        drop(old);
        let set_age = |id: &str, days: u64| {
            let p = log_path(&unit_dir(d.path(), Kind::Session, id).unwrap());
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
            fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        set_age("old", 40);
        assert_eq!(sweep_expired(d.path(), Kind::Session, 0), 0);
        assert_eq!(sweep_expired(d.path(), Kind::Session, 30), 1);
        assert!(!CrewLog::exists(d.path(), Kind::Session, "old"));
        assert!(CrewLog::exists(d.path(), Kind::Session, "new"));
    }
}
