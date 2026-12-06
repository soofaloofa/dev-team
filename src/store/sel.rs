//! Security Event Log (SEL): append-only, tamper-evident, HMAC-SHA256 hash-chained audit trail.
//!
//! Layout under a data dir (default `paths::home()`):
//!   `security_events.jsonl`      live log
//!   `security_events.d/`         closed segments, each an independent chain
//!   `trust/sel_hmac.key`         32-byte signing key (0600, outside the log dir)
//!
//! Each record's `entry_hash` = HMAC(key, canonical JSON of the record with `entry_hash` removed),
//! and carries the previous record's hash in `prev_hash`. At the size ceiling the live log is
//! rotated into a segment and the new live log starts with a `sel_rotation` event whose metadata
//! names the closed segment and its tip, so removing the newest segment is detected.
use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const DEFAULT_KEEP_SEGMENTS: usize = 7;
pub const RETENTION_DAYS: i64 = 365;
const MAX_FIELD: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SecurityEvent {
    pub event_id: String,
    pub timestamp: String,
    pub event_type: String,
    pub caller_identity: String,
    pub agent: String,
    pub source: String,
    pub operation: String,
    pub tool_kind: String,
    pub outcome: String,
    pub resources: String,
    pub error: String,
    pub metadata: Value,
    pub prev_hash: String,
    #[serde(default)]
    pub entry_hash: String,
}

impl SecurityEvent {
    pub fn new(event_type: &str, operation: &str, outcome: &str) -> Self {
        Self {
            event_id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            event_type: event_type.into(),
            caller_identity: String::new(),
            agent: String::new(),
            source: String::new(),
            operation: operation.into(),
            tool_kind: String::new(),
            outcome: outcome.into(),
            resources: String::new(),
            error: String::new(),
            metadata: Value::Null,
            prev_hash: String::new(),
            entry_hash: String::new(),
        }
    }
    pub fn with_resources(mut self, r: &str) -> Self {
        self.resources = r.into();
        self
    }
    pub fn with_error(mut self, e: &str) -> Self {
        self.error = e.into();
        self
    }
    pub fn with_source(mut self, s: &str) -> Self {
        self.source = s.into();
        self
    }
    pub fn with_tool_kind(mut self, s: &str) -> Self {
        self.tool_kind = s.into();
        self
    }
    pub fn with_metadata(mut self, m: Value) -> Self {
        self.metadata = m;
        self
    }

    /// Write-time redaction: free-form text fields and metadata strings are masked (then clipped)
    /// before the record is hashed. Identity-shaped fields stay verbatim.
    fn redacted(mut self) -> Self {
        let clip = |s: &str| -> String {
            let r = crate::redact::redact(s);
            if r.chars().count() > MAX_FIELD {
                r.chars().take(MAX_FIELD).collect()
            } else {
                r
            }
        };
        self.operation = clip(&self.operation);
        self.resources = clip(&self.resources);
        self.error = clip(&self.error);
        self.outcome = clip(&self.outcome);
        self.tool_kind = clip(&self.tool_kind);
        self.metadata = crate::redact::redact_value(&self.metadata);
        self
    }

    fn canonical(&self) -> String {
        let mut c = self.clone();
        c.entry_hash.clear();
        serde_json::to_string(&c).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Verification {
    pub entries: usize,
    pub segments: usize,
    /// Human-readable problems; empty means intact.
    pub problems: Vec<String>,
}

impl Verification {
    pub fn intact(&self) -> bool {
        self.problems.is_empty()
    }
}

pub struct Sel {
    dir: PathBuf,
    max_bytes: u64,
    keep_segments: usize,
}

impl Sel {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: DEFAULT_MAX_BYTES,
            keep_segments: DEFAULT_KEEP_SEGMENTS,
        }
    }
    pub fn default_location() -> Self {
        Self::at(crate::paths::home())
    }
    pub fn with_max_bytes(mut self, n: u64) -> Self {
        self.max_bytes = n;
        self
    }
    pub fn with_keep_segments(mut self, n: usize) -> Self {
        self.keep_segments = n;
        self
    }

    pub fn live_path(&self) -> PathBuf {
        self.dir.join("security_events.jsonl")
    }
    pub fn segments_dir(&self) -> PathBuf {
        self.dir.join("security_events.d")
    }
    pub fn key_path(&self) -> PathBuf {
        self.dir.join("trust").join("sel_hmac.key")
    }
    fn lock_path(&self) -> PathBuf {
        self.dir.join("security_events.lock")
    }

    fn load_key(&self, create: bool) -> Result<Vec<u8>> {
        let p = self.key_path();
        match fs::read(&p) {
            Ok(k) if k.len() >= 32 => return Ok(k),
            Ok(_) => bail!(
                "SEL key {} is shorter than 32 bytes; restore it from backup or remove it to start a new chain",
                p.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {}
            Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
        }
        let dir = p.parent().unwrap();
        fs::create_dir_all(dir)?;
        restrict(dir, 0o700);
        let mut key = Vec::with_capacity(32);
        key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        // create_new: exactly one concurrent creator wins; losers load the winner's key.
        match open_private(&p, true) {
            Ok(mut f) => {
                f.write_all(&key)?;
                f.sync_all().ok();
                Ok(key)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                for _ in 0..50 {
                    if let Ok(k) = fs::read(&p) {
                        if k.len() >= 32 {
                            return Ok(k);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                bail!("SEL key {} unreadable", p.display())
            }
            Err(e) => Err(e).with_context(|| format!("create {}", p.display())),
        }
    }

    fn mac(key: &[u8], ev: &SecurityEvent) -> String {
        let mut m = HmacSha256::new_from_slice(key).expect("hmac key");
        m.update(ev.canonical().as_bytes());
        hex::encode(m.finalize().into_bytes())
    }

    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.dir)?;
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.lock_path())?;
        f.lock().context("lock SEL chain")?;
        Ok(f)
    }

    /// Append one event (redacted, chained, signed). Returns the stored record.
    pub fn append(&self, ev: SecurityEvent) -> Result<SecurityEvent> {
        let key = self.load_key(true)?;
        let _lock = self.lock()?;
        let live = self.live_path();
        if fs::metadata(&live).map(|m| m.len()).unwrap_or(0) >= self.max_bytes {
            self.rotate(&key)?;
        }
        let mut ev = ev.redacted();
        ev.prev_hash = last_hash(&live)?;
        ev.entry_hash = Self::mac(&key, &ev);
        self.write_line(&live, &ev)?;
        Ok(ev)
    }

    fn write_line(&self, path: &Path, ev: &SecurityEvent) -> Result<()> {
        let mut f =
            open_private(path, false).with_context(|| format!("open {}", path.display()))?;
        f.write_all(format!("{}\n", serde_json::to_string(ev)?).as_bytes())?;
        Ok(())
    }

    /// Move the live log into `security_events.d/` and start a new live chain with a boundary event.
    fn rotate(&self, key: &[u8]) -> Result<()> {
        let live = self.live_path();
        let tip = last_hash(&live)?;
        let seg_dir = self.segments_dir();
        fs::create_dir_all(&seg_dir)?;
        restrict(&seg_dir, 0o700);
        let seq = list_segments(&seg_dir)
            .last()
            .and_then(|p| segment_seq(p))
            .map_or(1, |n| n + 1);
        let name = format!(
            "{seq:06}-{}.jsonl",
            chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
        );
        fs::rename(&live, seg_dir.join(&name))?;
        let mut b = SecurityEvent::new("sel_rotation", "rotate", "rotated")
            .with_source("sel")
            .with_metadata(json!({"previous_segment": name, "previous_tip": tip}))
            .redacted();
        b.entry_hash = Self::mac(key, &b);
        self.write_line(&live, &b)?;
        self.prune()?;
        Ok(())
    }

    /// Enforce count and age retention on closed segments. Returns the number removed.
    pub fn prune(&self) -> Result<usize> {
        let segs = list_segments(&self.segments_dir());
        let mut removed = 0;
        let cutoff = std::time::SystemTime::now()
            - std::time::Duration::from_secs(RETENTION_DAYS as u64 * 86400);
        let excess = segs.len().saturating_sub(self.keep_segments);
        for (i, p) in segs.iter().enumerate() {
            let old = fs::metadata(p)
                .and_then(|m| m.modified())
                .map(|t| t < cutoff)
                .unwrap_or(false);
            if (i < excess || old) && fs::remove_file(p).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// The most recent `n` events across the live log and (if needed) newest segments.
    pub fn recent(&self, n: usize) -> Result<Vec<SecurityEvent>> {
        let mut files = list_segments(&self.segments_dir());
        files.push(self.live_path());
        let mut out: Vec<SecurityEvent> = vec![];
        for p in files.iter().rev() {
            let evs = read_events(p).0;
            let mut chunk: Vec<SecurityEvent> = evs;
            chunk.extend(out);
            out = chunk;
            if out.len() >= n {
                break;
            }
        }
        let skip = out.len().saturating_sub(n);
        Ok(out.split_off(skip))
    }

    /// Verify every segment and the live log: signatures, chain links and rotation boundaries.
    pub fn verify(&self) -> Result<Verification> {
        let mut v = Verification::default();
        let key = match self.load_key(false) {
            Ok(k) => k,
            Err(e) => {
                if !self.live_path().exists() && list_segments(&self.segments_dir()).is_empty() {
                    return Ok(v);
                }
                v.problems.push(format!("cannot load signing key: {e:#}"));
                return Ok(v);
            }
        };
        let segs_dir = self.segments_dir();
        if segs_dir.exists() {
            let md = fs::symlink_metadata(&segs_dir)?;
            if md.file_type().is_symlink() || !md.is_dir() {
                v.problems.push(format!(
                    "{} is not a plain directory; segment history unverifiable",
                    segs_dir.display()
                ));
                return Ok(v);
            }
        }
        let mut files = list_segments(&segs_dir);
        v.segments = files.len();
        // Segment numbers must be contiguous from the oldest retained one.
        for w in files.windows(2) {
            if let (Some(a), Some(b)) = (segment_seq(&w[0]), segment_seq(&w[1])) {
                if b != a + 1 {
                    v.problems.push(format!(
                        "segment gap between {a} and {b} (a segment was removed)"
                    ));
                }
            }
        }
        let mut prev_tip: Option<(String, String)> = None; // (segment name, tip hash)
        files.push(self.live_path());
        let n_files = files.len();
        for (i, p) in files.iter().enumerate() {
            let is_live = i + 1 == n_files;
            let label = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if is_live && !p.exists() {
                if let Some((seg, _)) = &prev_tip {
                    v.problems
                        .push(format!("live log missing after rotated segment {seg}"));
                }
                continue;
            }
            let (events, bad_lines) = read_events(p);
            for l in bad_lines {
                v.problems
                    .push(format!("{label}: line {l} is not a valid record"));
            }
            let mut prev = String::new();
            for (idx, ev) in events.iter().enumerate() {
                v.entries += 1;
                if ev.prev_hash != prev {
                    v.problems.push(format!(
                        "{label}: entry {} ({}) breaks the chain (record removed, reordered or altered)",
                        idx + 1,
                        ev.event_id
                    ));
                }
                if !ct_eq(&Self::mac(&key, ev), &ev.entry_hash) {
                    v.problems.push(format!(
                        "{label}: entry {} ({}) has an invalid signature (tampered)",
                        idx + 1,
                        ev.event_id
                    ));
                }
                prev = ev.entry_hash.clone();
                if idx == 0 && is_live {
                    if let Some((seg, tip)) = &prev_tip {
                        let ok = ev.event_type == "sel_rotation"
                            && ev.metadata["previous_tip"].as_str() == Some(tip.as_str())
                            && ev.metadata["previous_segment"].as_str() == Some(seg.as_str());
                        if !ok {
                            v.problems.push(format!(
                                "{label}: live log does not continue from segment {seg} (rotation boundary missing or altered)"
                            ));
                        }
                    }
                }
            }
            if !is_live {
                prev_tip = Some((label, prev));
            }
        }
        Ok(v)
    }
}

/// Convenience for the gate: log a tool decision best-effort at `dir`.
pub fn log_tool_decision(
    dir: &Path,
    source: &str,
    tool: &str,
    decision: &str,
    reason: &str,
    input: &Value,
    cwd: &str,
) {
    let ev = SecurityEvent::new("tool_invocation", tool, decision)
        .with_source(source)
        .with_tool_kind(tool)
        .with_error(if decision == "deny" { reason } else { "" })
        .with_resources(&resource_summary(input))
        .with_metadata(json!({"reason": reason, "cwd": cwd}));
    if let Err(e) = Sel::at(dir).append(ev) {
        tracing::warn!("SEL append failed: {e:#}");
    }
}

fn resource_summary(input: &Value) -> String {
    for k in ["command", "path", "file_path", "pattern"] {
        if let Some(s) = input.get(k).and_then(|v| v.as_str()) {
            return s.to_string();
        }
    }
    String::new()
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

fn open_private(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.append(!create_new).write(create_new);
    if create_new {
        o.create_new(true);
    } else {
        o.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn restrict(_p: &Path, _mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(_p, fs::Permissions::from_mode(_mode));
    }
}

fn list_segments(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl") && segment_seq(p).is_some())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn segment_seq(p: &Path) -> Option<u64> {
    p.file_name()?.to_str()?.split('-').next()?.parse().ok()
}

/// Parsed events plus 1-based numbers of lines that failed to parse.
fn read_events(p: &Path) -> (Vec<SecurityEvent>, Vec<usize>) {
    let Ok(text) = fs::read_to_string(p) else {
        return (vec![], vec![]);
    };
    let (mut ev, mut bad) = (vec![], vec![]);
    for (i, l) in text.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SecurityEvent>(l) {
            Ok(e) => ev.push(e),
            Err(_) => bad.push(i + 1),
        }
    }
    (ev, bad)
}

/// `entry_hash` of the last parseable record, or "" for an absent/empty log. Reads only the tail.
fn last_hash(p: &Path) -> Result<String> {
    let mut f = match File::open(p) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e).with_context(|| format!("open {}", p.display())),
    };
    let len = f.metadata()?.len();
    let mut window = 64 * 1024u64;
    loop {
        let start = len.saturating_sub(window);
        f.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0); // possibly partial
        }
        for l in lines.iter().rev() {
            if let Ok(e) = serde_json::from_str::<SecurityEvent>(l) {
                return Ok(e.entry_hash);
            }
        }
        if start == 0 {
            return Ok(String::new());
        }
        window *= 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(op: &str) -> SecurityEvent {
        SecurityEvent::new("tool_invocation", op, "allow").with_source("test")
    }

    #[test]
    fn appends_chain_and_verifies() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        let a = s.append(ev("bash")).unwrap();
        let b = s.append(ev("read_file")).unwrap();
        assert_eq!(a.prev_hash, "");
        assert_eq!(b.prev_hash, a.entry_hash);
        let v = s.verify().unwrap();
        assert!(v.intact(), "{:?}", v.problems);
        assert_eq!(v.entries, 2);
        assert_eq!(s.recent(1).unwrap()[0].operation, "read_file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::metadata(s.key_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
    }

    #[test]
    fn empty_log_verifies() {
        let t = tempfile::tempdir().unwrap();
        assert!(Sel::at(t.path()).verify().unwrap().intact());
    }

    #[test]
    fn redacts_before_signing() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        s.append(
            ev("bash")
                .with_resources("curl -H 'Authorization: Bearer abcdef0123456789abcdef'")
                .with_metadata(json!({"note": "password=hunter22xyz"})),
        )
        .unwrap();
        let raw = fs::read_to_string(s.live_path()).unwrap();
        assert!(!raw.contains("abcdef0123456789abcdef") && !raw.contains("hunter22xyz"));
        assert!(s.verify().unwrap().intact());
    }

    #[test]
    fn detects_edit_deletion_and_reorder() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        for i in 0..4 {
            s.append(ev(&format!("op{i}"))).unwrap();
        }
        let orig = fs::read_to_string(s.live_path()).unwrap();
        let lines: Vec<&str> = orig.lines().collect();

        // edit a field
        fs::write(s.live_path(), orig.replace("op1", "evil")).unwrap();
        let v = s.verify().unwrap();
        assert!(!v.intact());
        assert!(v.problems.iter().any(|p| p.contains("invalid signature")));

        // delete a middle record
        let del = [lines[0], lines[2], lines[3]].join("\n") + "\n";
        fs::write(s.live_path(), del).unwrap();
        assert!(s
            .verify()
            .unwrap()
            .problems
            .iter()
            .any(|p| p.contains("breaks the chain")));

        // reorder
        let re = [lines[0], lines[2], lines[1], lines[3]].join("\n") + "\n";
        fs::write(s.live_path(), re).unwrap();
        assert!(!s.verify().unwrap().intact());

        // garbage line
        fs::write(s.live_path(), format!("{orig}not json\n")).unwrap();
        assert!(s
            .verify()
            .unwrap()
            .problems
            .iter()
            .any(|p| p.contains("not a valid record")));

        // restore: intact again
        fs::write(s.live_path(), orig).unwrap();
        assert!(s.verify().unwrap().intact());
    }

    #[test]
    fn wrong_key_fails_verification() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        s.append(ev("a")).unwrap();
        fs::write(s.key_path(), [7u8; 32]).unwrap();
        assert!(!s.verify().unwrap().intact());
    }

    #[test]
    fn short_key_refused() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        s.append(ev("a")).unwrap();
        fs::write(s.key_path(), [7u8; 5]).unwrap();
        assert!(s.append(ev("b")).is_err());
    }

    #[test]
    fn rotates_prunes_and_verifies_across_segments() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path()).with_max_bytes(600).with_keep_segments(2);
        for i in 0..30 {
            s.append(ev(&format!("op{i}"))).unwrap();
        }
        let segs = list_segments(&s.segments_dir());
        assert_eq!(segs.len(), 2, "retention keeps newest 2");
        let first_live = read_events(&s.live_path()).0;
        assert_eq!(first_live[0].event_type, "sel_rotation");
        let v = s.verify().unwrap();
        assert!(v.intact(), "{:?}", v.problems);
        // newest segment removed -> live boundary no longer continues
        fs::remove_file(segs.last().unwrap()).unwrap();
        assert!(!s.verify().unwrap().intact());
    }

    #[test]
    fn missing_middle_segment_detected() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path()).with_max_bytes(500).with_keep_segments(10);
        for i in 0..40 {
            s.append(ev(&format!("op{i}"))).unwrap();
        }
        let segs = list_segments(&s.segments_dir());
        assert!(segs.len() >= 3);
        fs::remove_file(&segs[1]).unwrap();
        assert!(s
            .verify()
            .unwrap()
            .problems
            .iter()
            .any(|p| p.contains("gap")));
    }

    #[test]
    fn concurrent_appends_keep_chain() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().to_path_buf();
        let hs: Vec<_> = (0..4)
            .map(|k| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    let s = Sel::at(&d);
                    for i in 0..10 {
                        s.append(ev(&format!("t{k}-{i}"))).unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let v = Sel::at(&dir).verify().unwrap();
        assert!(v.intact(), "{:?}", v.problems);
        assert_eq!(v.entries, 40);
    }

    #[test]
    fn tool_decision_helper_writes_event() {
        let t = tempfile::tempdir().unwrap();
        log_tool_decision(
            t.path(),
            "cli",
            "bash",
            "deny",
            "rm -rf",
            &json!({"command":"rm -rf /"}),
            "/w",
        );
        let r = Sel::at(t.path()).recent(5).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].outcome, "deny");
        assert_eq!(r[0].resources, "rm -rf /");
    }
}
