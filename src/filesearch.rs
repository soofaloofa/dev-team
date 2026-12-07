//! File search (port of KiroCrew `file-search.md`): fuzzy name search for files and directories,
//! one-level path completion, and `@path` mention expansion for chat/run prompts.
//!
//! * A mentioned **file** is inlined as an `<attached_file N path="...">` block appended to the
//!   prompt (the `@token` itself becomes `[attached_file N] /abs/path`).
//! * A mentioned **folder** (`@rel/` with a trailing slash, or an existing directory) is a path
//!   reference only: the agent explores it with its own tools. Nothing is listed or inlined.
//! * Sensitive paths (via the Gate's rules) and non-text/oversized files are never inlined.
use crate::tools::builtin::ExtraTool;
use crate::tools::gate::{Gate, Mode};
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub mod grep;

pub const MIN_QUERY: usize = 2;
pub const DEFAULT_LIMIT: usize = 15;
pub const LIMIT_CEILING: usize = 60;
const WALK_MAX_SCAN: usize = 50_000;
const WALK_MAX_DIRS: usize = 20_000;
const WALK_TIME_BUDGET: Duration = Duration::from_secs(10);
/// Largest file inlined by a mention.
pub const MAX_ATTACH_BYTES: usize = 64 * 1024;
/// Total bytes inlined across all mentions in one prompt.
pub const MAX_ATTACH_TOTAL: usize = 256 * 1024;
const MAX_MENTIONS: usize = 20;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    "dist",
    "build",
    ".next",
    ".idea",
    ".cache",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kinds {
    All,
    Files,
    Dirs,
}

impl Kinds {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "files" => Kinds::Files,
            "dirs" => Kinds::Dirs,
            _ => Kinds::All,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Path relative to the search root (directories carry no trailing slash).
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub score: f64,
    /// Bytes (0 for directories).
    pub size: u64,
    /// Modification time, seconds since the epoch (0 when unknown).
    pub mtime: u64,
}

/// One walked entry; the unit the per-root index stores.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub rel: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
}

/// Greedy in-order subsequence match: (chars consumed, longest consecutive run).
fn subsequence_run(q: &[char], hay: &[char]) -> (usize, usize) {
    let (mut qi, mut cons, mut max_run) = (0usize, 0usize, 0usize);
    for &ch in hay {
        if qi < q.len() && ch == q[qi] {
            qi += 1;
            cons += 1;
            max_run = max_run.max(cons);
        } else {
            cons = 0;
        }
    }
    (qi, max_run)
}

/// Fuzzy score of `q` (already lower-cased) against a file name / relative path. 0 = no match.
pub fn fuzzy_score(q: &str, name: &str, rel: &str) -> f64 {
    let nl = name.to_lowercase();
    let rl = rel.to_lowercase();
    let stem = nl.rsplit_once('.').map(|(s, _)| s).unwrap_or(&nl);
    let mut score;
    if q == nl || q == stem {
        score = 100.0;
    } else if nl.starts_with(q) {
        score = 50.0;
    } else if nl.contains(q) {
        score = 30.0;
    } else if rl.contains(q) {
        score = 10.0;
    } else {
        let qc: Vec<char> = q.chars().collect();
        let nc: Vec<char> = nl.chars().collect();
        let (mut qi, mut run) = subsequence_run(&qc, &nc);
        let mut matched_len = nc.len();
        if qi < qc.len() {
            let rc: Vec<char> = rl.chars().collect();
            (qi, run) = subsequence_run(&qc, &rc);
            matched_len = rc.len();
        }
        if qi < qc.len() {
            return 0.0;
        }
        let coverage = qc.len() as f64 / matched_len.max(1) as f64;
        score = 5.0 + 15.0 * (run as f64 / qc.len() as f64) + 5.0 * coverage;
    }
    score += (5.0 - nl.chars().count() as f64 * 0.1).max(0.0);
    score
}

pub(crate) fn rel_string(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Walk `root` collecting candidates. Dot-prefixed FILES are excluded; dot-prefixed DIRECTORIES
/// are offered as candidates but never descended; `SKIP_DIRS` and sensitive paths are dropped.
/// Returns the entries and whether a cap or the time budget cut the walk short.
pub fn walk_entries(root: &Path, max_scan: usize) -> (Vec<Entry>, bool) {
    let gate = Gate::new(Mode::Readonly, root);
    let start = Instant::now();
    let (mut scanned, mut dirs) = (0usize, 0usize);
    let mut out = Vec::new();
    let mut truncated = false;
    let mut it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(e) = it.next() {
        let Ok(e) = e else { continue };
        if e.depth() == 0 {
            continue;
        }
        if start.elapsed() > WALK_TIME_BUDGET || scanned >= max_scan || dirs >= WALK_MAX_DIRS {
            truncated = true;
            break;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let is_dir = e.file_type().is_dir();
        if is_dir {
            if SKIP_DIRS.contains(&name.as_str()) {
                it.skip_current_dir();
                continue;
            }
            dirs += 1;
        } else if !e.file_type().is_file() || name.starts_with('.') {
            continue;
        }
        let dot_dir = is_dir && name.starts_with('.');
        if dot_dir {
            it.skip_current_dir();
        }
        scanned += 1;
        if gate.is_sensitive(e.path()) {
            continue;
        }
        let md = e.metadata().ok();
        out.push(Entry {
            rel: rel_string(root, e.path()),
            name,
            is_dir,
            size: if is_dir {
                0
            } else {
                md.as_ref().map(|m| m.len()).unwrap_or(0)
            },
            mtime: md
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
        });
    }
    (out, truncated)
}

/// Rank `entries` for `query`: score, then files before directories, then shorter NAME, then
/// most recently modified, then path (a stable final tiebreak).
pub fn rank(entries: &[Entry], query: &str, kinds: Kinds, limit: usize) -> Vec<Hit> {
    let q = query.trim().to_lowercase();
    if q.chars().count() < MIN_QUERY {
        return vec![];
    }
    let limit = limit.clamp(1, LIMIT_CEILING);
    let mut hits: Vec<Hit> = entries
        .iter()
        .filter(|e| match kinds {
            Kinds::Files => !e.is_dir,
            Kinds::Dirs => e.is_dir,
            Kinds::All => true,
        })
        .filter_map(|e| {
            let s = fuzzy_score(&q, &e.name, &e.rel);
            (s > 0.0).then(|| Hit {
                path: e.rel.clone(),
                name: e.name.clone(),
                is_dir: e.is_dir,
                score: s,
                size: e.size,
                mtime: e.mtime,
            })
        })
        .collect();
    hits.sort_by(|a, b| {
        // Whole-point score buckets: the fractional part is only a name-length bonus, which the
        // explicit "shorter name" key below ranks, so files can precede directories on a tie.
        (b.score as i64)
            .cmp(&(a.score as i64))
            .then(a.is_dir.cmp(&b.is_dir))
            .then(a.name.chars().count().cmp(&b.name.chars().count()))
            .then(b.mtime.cmp(&a.mtime))
            .then(a.path.cmp(&b.path))
    });
    hits.truncate(limit);
    hits
}

/// Fuzzy name search under `root` (walks fresh every call). Queries shorter than [`MIN_QUERY`]
/// return nothing.
pub fn search(root: &Path, query: &str, kinds: Kinds, limit: usize) -> Vec<Hit> {
    if query.trim().chars().count() < MIN_QUERY {
        return vec![];
    }
    let (entries, _) = walk_entries(root, WALK_MAX_SCAN);
    rank(&entries, query, kinds, limit)
}

// ---- per-root index ----

/// Cap on indexed entries per root.
pub const INDEX_MAX_ENTRIES: usize = 50_000;
const INDEX_TTL: Duration = Duration::from_secs(30);

/// In-memory name index of one root, rebuilt when the root's mtime changes or it ages out.
#[derive(Debug)]
pub struct FileIndex {
    pub entries: Vec<Entry>,
    /// The walk hit the entry cap or time budget; results may be incomplete.
    pub truncated: bool,
    built: Instant,
    root_mtime: Option<std::time::SystemTime>,
}

fn index_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<FileIndex>>> {
    static C: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<FileIndex>>>,
    > = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

fn mtime_of(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// The cached index for `root` (canonicalised), built on first use.
pub fn index_for(root: &Path) -> std::sync::Arc<FileIndex> {
    let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let now_mtime = mtime_of(&key);
    if let Some(ix) = index_cache().lock().unwrap().get(&key) {
        if ix.built.elapsed() < INDEX_TTL && ix.root_mtime == now_mtime {
            return ix.clone();
        }
    }
    let (entries, truncated) = walk_entries(&key, INDEX_MAX_ENTRIES);
    let ix = std::sync::Arc::new(FileIndex {
        entries,
        truncated,
        built: Instant::now(),
        root_mtime: now_mtime,
    });
    index_cache().lock().unwrap().insert(key, ix.clone());
    ix
}

/// Build the index for `root` on a background thread (call at session start).
pub fn warm(root: &Path) {
    let r = root.to_path_buf();
    std::thread::spawn(move || {
        let _ = index_for(&r);
    });
}

/// Drop the cached index of `root` (after the agent writes files).
pub fn invalidate(root: &Path) {
    let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    index_cache().lock().unwrap().remove(&key);
}

/// Like [`search`] but through the per-root index; the flag says the index was truncated.
pub fn search_indexed(root: &Path, query: &str, kinds: Kinds, limit: usize) -> (Vec<Hit>, bool) {
    let ix = index_for(root);
    (rank(&ix.entries, query, kinds, limit), ix.truncated)
}

// ---- path completion ----

/// Directory entries scanned per completion.
pub const PATH_COMPLETE_MAX_SCAN: usize = 5000;
/// Rows returned per completion.
pub const PATH_COMPLETE_MAX_RESULTS: usize = 60;

#[derive(Debug, Clone, PartialEq)]
pub struct CompleteEntry {
    /// Path relative to the root, `/`-separated, no trailing slash.
    pub path: String,
    pub name: String,
    /// `file` | `dir`
    pub kind: &'static str,
    pub size: u64,
    pub mtime: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completion {
    pub results: Vec<CompleteEntry>,
    /// The typed directory names something outside the root (answered empty).
    pub outside: bool,
}

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Lexically resolve `dir` to segments under `root`. `None` = outside the root (absolute, drive
/// or UNC shaped, or a `..` run ending elsewhere). Touches no filesystem.
fn completion_segments(root: &Path, dir: &str) -> Option<Vec<String>> {
    let b = dir.as_bytes();
    let drive = b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic();
    if dir.starts_with(is_sep) || drive {
        return None;
    }
    let base: Vec<String> = root
        .to_string_lossy()
        .split(is_sep)
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect();
    let mut walked = base.clone();
    for raw in dir.split(is_sep) {
        match raw {
            "" | "." => {}
            ".." => {
                walked.pop()?;
            }
            n => walked.push(n.to_string()),
        }
    }
    if walked.len() < base.len() || walked[..base.len()] != base[..] {
        return None;
    }
    Some(walked[base.len()..].to_vec())
}

/// One directory level of `dir` under `root`, entries starting with `q` (case-insensitive).
/// Containment is lexical; every component is checked with `symlink_metadata` and a link anywhere
/// ends the walk; link entries are never offered; dot entries show only when `q` starts with a
/// dot; sensitive entries are hidden; NUL in `dir` counts as empty.
pub fn path_complete(root: &Path, dir: &str, q: &str) -> Completion {
    let dir = if dir.contains('\0') { "" } else { dir };
    let q = if q.contains('\0') { "" } else { q };
    let Some(segments) = completion_segments(root, dir) else {
        return Completion {
            results: vec![],
            outside: true,
        };
    };
    let mut cur = root.to_path_buf();
    for seg in &segments {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            _ => return Completion::default(),
        }
    }
    let Ok(rd) = std::fs::read_dir(&cur) else {
        return Completion::default();
    };
    let gate = Gate::new(Mode::Readonly, root);
    let want_hidden = q.starts_with('.');
    let lowered = q.to_lowercase();
    let mut rows: Vec<CompleteEntry> = Vec::new();
    for (scanned, e) in rd.flatten().enumerate() {
        if scanned >= PATH_COMPLETE_MAX_SCAN {
            break;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && !want_hidden {
            continue;
        }
        if !lowered.is_empty() && !name.to_lowercase().starts_with(&lowered) {
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(e.path()) else {
            continue;
        };
        if md.file_type().is_symlink() || !(md.is_dir() || md.is_file()) {
            continue;
        }
        if gate.is_sensitive(&e.path()) {
            continue;
        }
        let rel = segments
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(name.as_str()))
            .collect::<Vec<_>>()
            .join("/");
        rows.push(CompleteEntry {
            path: rel,
            name,
            kind: if md.is_dir() { "dir" } else { "file" },
            size: if md.is_dir() { 0 } else { md.len() },
            mtime: md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
        });
    }
    rows.sort_by(|a, b| {
        (a.kind != "dir")
            .cmp(&(b.kind != "dir"))
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    rows.truncate(PATH_COMPLETE_MAX_RESULTS);
    Completion {
        results: rows,
        outside: false,
    }
}

/// Shell-style completion of one typed prefix like `src/ma`: candidates keep the typed directory
/// part and dirs get a trailing `/`.
pub fn complete_prefix(root: &Path, prefix: &str) -> Vec<String> {
    let (dir_part, name_part) = match prefix.rfind(is_sep) {
        Some(i) => (&prefix[..=i], &prefix[i + 1..]),
        None => ("", prefix),
    };
    path_complete(root, dir_part, name_part)
        .results
        .into_iter()
        .map(|e| {
            format!(
                "{dir_part}{}{}",
                e.name,
                if e.kind == "dir" { "/" } else { "" }
            )
        })
        .collect()
}

/// Completion candidates for the last token of a REPL line: `@` + 2 or more characters searches
/// names (candidates keep the `@`), `./` and `../` complete a path.
pub fn complete_line(root: &Path, line: &str) -> Vec<String> {
    let tok = line.rsplit(char::is_whitespace).next().unwrap_or("");
    if let Some(q) = tok.strip_prefix('@') {
        if q.contains('/') {
            return complete_prefix(root, q)
                .into_iter()
                .map(|c| format!("@{c}"))
                .collect();
        }
        let (hits, _) = search_indexed(root, q, Kinds::All, DEFAULT_LIMIT);
        return hits
            .into_iter()
            .map(|h| format!("@{}{}", h.path, if h.is_dir { "/" } else { "" }))
            .collect();
    }
    if tok.starts_with("./") || tok.starts_with("../") {
        return complete_prefix(root, tok);
    }
    vec![]
}

// ---- @mentions ----

/// One `@token` found in a prompt: byte range of the whole token (including `@`) and its body.
#[derive(Debug, Clone, PartialEq)]
pub struct Mention {
    pub start: usize,
    pub end: usize,
    pub body: String,
}

fn is_boundary(c: Option<char>) -> bool {
    match c {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | ',' | ';'),
    }
}

/// Find `@path` tokens: `@` at a boundary, body with no whitespace or `@`. Trailing sentence
/// punctuation is excluded from the body. Email addresses and `@scope/pkg` lookalikes are
/// resolved against the filesystem later, so an unresolved token is simply left alone.
pub fn find_mentions(text: &str) -> Vec<Mention> {
    let mut out = Vec::new();
    let mut prev: Option<char> = None;
    let mut iter = text.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if c == '@' && is_boundary(prev) {
            let mut end = i + 1;
            while let Some(&(j, d)) = iter.peek() {
                if d.is_whitespace() || d == '@' {
                    break;
                }
                end = j + d.len_utf8();
                iter.next();
            }
            let mut body = &text[i + 1..end];
            while let Some(last) = body.chars().last() {
                if matches!(
                    last,
                    '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\''
                ) {
                    body = &body[..body.len() - last.len_utf8()];
                } else {
                    break;
                }
            }
            if !body.is_empty() && body != "/" {
                out.push(Mention {
                    start: i,
                    end: i + 1 + body.len(),
                    body: body.to_string(),
                });
            }
            prev = None;
            continue;
        }
        prev = Some(c);
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expanded {
    /// Prompt with resolved tokens rewritten and attachment blocks appended.
    pub text: String,
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    /// Human-visible notes (skipped sensitive/binary/oversized/unreadable mentions).
    pub notes: Vec<String>,
}

fn is_probably_text(bytes: &[u8]) -> bool {
    !bytes[..bytes.len().min(8192)].contains(&0) && std::str::from_utf8(bytes).is_ok()
}

/// Expand `@path` mentions against `cwd`. Unresolvable tokens are left verbatim.
pub fn expand_mentions(prompt: &str, cwd: &Path) -> Expanded {
    let gate = Gate::new(Mode::Readonly, cwd);
    let mut result = Expanded {
        text: prompt.to_string(),
        files: vec![],
        dirs: vec![],
        notes: vec![],
    };
    let mentions = find_mentions(prompt);
    if mentions.is_empty() {
        return result;
    }
    let mut out = String::new();
    let mut blocks = String::new();
    let mut last = 0usize;
    let mut total = 0usize;
    let mut used = 0usize;
    for m in mentions {
        if used >= MAX_MENTIONS {
            break;
        }
        let want_dir = m.body.ends_with('/');
        let p = gate.resolve(m.body.trim_end_matches('/'));
        let Ok(meta) = std::fs::metadata(&p) else {
            continue;
        };
        if gate.is_sensitive(&p) {
            result
                .notes
                .push(format!("@{}: skipped (sensitive path)", m.body));
            continue;
        }
        if meta.is_dir() {
            if result.dirs.contains(&p) {
                // fall through to rewrite only
            } else {
                result.dirs.push(p.clone());
            }
            out.push_str(&prompt[last..m.start]);
            out.push_str(&format!("[attached_folder] {}", p.display()));
            last = m.end;
            used += 1;
            continue;
        }
        if want_dir || !meta.is_file() {
            continue;
        }
        let idx = match result.files.iter().position(|f| f == &p) {
            Some(i) => i + 1,
            None => {
                let bytes = match std::fs::read(&p) {
                    Ok(b) => b,
                    Err(e) => {
                        result.notes.push(format!("@{}: unreadable ({e})", m.body));
                        continue;
                    }
                };
                if !is_probably_text(&bytes) {
                    result
                        .notes
                        .push(format!("@{}: skipped (binary file)", m.body));
                    continue;
                }
                if total >= MAX_ATTACH_TOTAL {
                    result.notes.push(format!(
                        "@{}: skipped (attachment budget exhausted)",
                        m.body
                    ));
                    continue;
                }
                let room = MAX_ATTACH_BYTES.min(MAX_ATTACH_TOTAL - total);
                let mut cut = bytes.len().min(room);
                while cut > 0 && std::str::from_utf8(&bytes[..cut]).is_err() {
                    cut -= 1;
                }
                let mut body = String::from_utf8_lossy(&bytes[..cut]).to_string();
                if cut < bytes.len() {
                    body.push_str(&format!(
                        "\n[truncated: {} of {} bytes shown]",
                        cut,
                        bytes.len()
                    ));
                    result.notes.push(format!("@{}: truncated", m.body));
                }
                total += cut;
                result.files.push(p.clone());
                let n = result.files.len();
                blocks.push_str(&format!(
                    "\n<attached_file {n} path=\"{}\">\n{}\n</attached_file>",
                    p.display(),
                    body.trim_end_matches('\n')
                ));
                n
            }
        };
        out.push_str(&prompt[last..m.start]);
        out.push_str(&format!("[attached_file {idx}] {}", p.display()));
        last = m.end;
        used += 1;
    }
    out.push_str(&prompt[last..]);
    if !blocks.is_empty() {
        out.push('\n');
        out.push_str(&blocks);
    }
    result.text = out;
    result
}

/// Existing files named by `@` mentions or bare path-like tokens in `text` (used to decide which
/// `fileMatch` steering applies). Paths are returned relative to `cwd` with `/` separators.
pub fn referenced_files(text: &str, cwd: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in text.split_whitespace() {
        let t = tok
            .trim_start_matches('@')
            .trim_matches(|c: char| {
                matches!(c, '"' | '\'' | '`' | ',' | ';' | ':' | ')' | '(' | '.')
            })
            .to_string();
        if t.is_empty() || t.len() > 400 || !(t.contains('.') || t.contains('/')) {
            continue;
        }
        let p = if Path::new(&t).is_absolute() {
            PathBuf::from(&t)
        } else {
            cwd.join(&t)
        };
        if p.is_file() {
            let rel = p
                .strip_prefix(cwd)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| t.clone());
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out
}

// ---- tool ----

/// `path/`  or `path  12.3 KB`, plus the parent directory when only the name would be ambiguous.
pub fn describe_hit(h: &Hit) -> String {
    if h.is_dir {
        format!("{}/  dir", h.path)
    } else {
        format!("{}  {}", h.path, human_size(h.size))
    }
}

pub fn human_size(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / (1 << 20) as f64)
    } else if n >= 1 << 10 {
        format!("{:.1} KB", n as f64 / (1 << 10) as f64)
    } else {
        format!("{n} B")
    }
}

/// `file_search` tool: fuzzy name search under the session cwd.
pub struct FileSearchTool {
    pub cwd: PathBuf,
}

#[async_trait]
impl ExtraTool for FileSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "file_search".into(),
            description:
                "Fuzzy-find files and directories by NAME under the working directory (use grep to \
                          search file contents). Returns paths relative to the working directory."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Name fragment, at least 2 characters."},
                    "kinds": {"type": "string", "description": "all (default) | files | dirs"},
                    "limit": {"type": "integer", "description": "Max results (default 15, max 60)."},
                    "path": {"type": "string", "description": "Subdirectory to search (default: working directory)."}
                },
                "required": ["query"]
            }),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(q) = input.get("query").and_then(|v| v.as_str()) else {
            return ToolOutput::err("`query` is required");
        };
        if q.trim().chars().count() < MIN_QUERY {
            return ToolOutput::err(format!("query must be at least {MIN_QUERY} characters"));
        }
        let kinds = Kinds::parse(input.get("kinds").and_then(|v| v.as_str()).unwrap_or("all"));
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_LIMIT);
        let gate = Gate::new(Mode::Readonly, &self.cwd);
        let root = match input.get("path").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => gate.resolve(p),
            _ => self.cwd.clone(),
        };
        if !root.is_dir() {
            return ToolOutput::err(format!("not a directory: {}", root.display()));
        }
        if gate.is_sensitive(&root) {
            return ToolOutput::err("access denied: sensitive path");
        }
        // The tool is read-only and so never prompts: keep it inside the workspace.
        let base = crate::tools::gate::canonical_lenient(&self.cwd);
        let canon = crate::tools::gate::canonical_lenient(&root);
        if !canon.starts_with(&base) {
            return ToolOutput::err("access denied: path is outside the working directory");
        }
        let q = q.to_string();
        let r = root.clone();
        let (hits, truncated) =
            tokio::task::spawn_blocking(move || search_indexed(&r, &q, kinds, limit))
                .await
                .unwrap_or_default();
        if hits.is_empty() {
            return ToolOutput::ok("no matches");
        }
        let mut lines: Vec<String> = hits.iter().map(describe_hit).collect();
        if truncated {
            lines.push("[index truncated: very large tree, results may be incomplete]".into());
        }
        ToolOutput::ok(lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("src/deep")).unwrap();
        std::fs::create_dir_all(r.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(r.join(".git")).unwrap();
        std::fs::write(r.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(r.join("src/deep/config.toml"), "a = 1\n").unwrap();
        std::fs::write(r.join("README.md"), "# hi\n").unwrap();
        std::fs::write(r.join("node_modules/x/main.js"), "x").unwrap();
        std::fs::write(r.join(".git/config"), "x").unwrap();
        std::fs::write(r.join(".env"), "SECRET=1").unwrap();
        std::fs::write(r.join("blob.bin"), [0u8, 1, 2, 255, 0]).unwrap();
        d
    }

    #[tokio::test]
    async fn tool_refuses_paths_outside_the_workspace() {
        let d = tree();
        let t = FileSearchTool {
            cwd: d.path().join("src"),
        };
        for p in ["/", "~", "..", d.path().to_str().unwrap()] {
            let o = t.call(json!({"query": "main", "path": p})).await;
            assert!(o.is_error, "{p}: {}", o.content);
        }
        let o = t.call(json!({"query": "main", "path": "deep"})).await;
        assert!(!o.is_error, "{}", o.content);
    }

    #[test]
    fn short_query_is_empty() {
        let d = tree();
        assert!(search(d.path(), "m", Kinds::All, 10).is_empty());
    }

    #[test]
    fn ranks_and_skips() {
        let d = tree();
        let h = search(d.path(), "main", Kinds::All, 10);
        assert_eq!(h[0].path, "src/main.rs");
        assert!(h.iter().all(|x| !x.path.contains("node_modules")));
        assert!(search(d.path(), "config", Kinds::All, 10)
            .iter()
            .all(|x| !x.path.starts_with(".git")));
        assert!(search(d.path(), ".env", Kinds::All, 10).is_empty());
        let dirs = search(d.path(), "deep", Kinds::Dirs, 10);
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].is_dir);
        assert!(search(d.path(), "deep", Kinds::Files, 10)
            .iter()
            .all(|x| !x.is_dir));
        // fuzzy subsequence
        assert_eq!(
            search(d.path(), "rdme", Kinds::All, 10)[0].path,
            "README.md"
        );
        assert_eq!(search(d.path(), "main", Kinds::All, 0).len(), 1);
    }

    #[test]
    fn completes_one_level() {
        let d = tree();
        assert_eq!(complete_prefix(d.path(), "s"), vec!["src/"]);
        assert_eq!(
            complete_prefix(d.path(), "src/"),
            vec!["src/deep/", "src/main.rs"]
        );
        assert!(complete_prefix(d.path(), "nope/").is_empty());
        assert!(complete_prefix(d.path(), ".e").is_empty()); // .env is sensitive
                                                             // dot entries only when the query starts with a dot
        assert!(!complete_prefix(d.path(), "")
            .iter()
            .any(|c| c.starts_with('.')));
        assert!(complete_prefix(d.path(), ".g").contains(&".git/".to_string()));
    }

    #[test]
    fn path_complete_never_leaves_the_root() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("proj");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "x").unwrap();
        std::fs::write(d.path().join("outside.txt"), "x").unwrap();
        for dir in [
            "../",
            "/etc/",
            "..",
            "src/../../",
            "C:\\x",
            "\\\\host\\share",
        ] {
            let c = path_complete(&root, dir, "");
            assert!(c.results.is_empty() && c.outside, "{dir}: {c:?}");
        }
        // up and back down into the same project stays inside
        let name = root.file_name().unwrap().to_string_lossy().to_string();
        let c = path_complete(&root, &format!("../{name}/src/"), "");
        assert!(
            !c.outside && c.results.len() == 1 && c.results[0].path == "src/a.rs",
            "{c:?}"
        );
        // `~/` is just an ordinary (absent) name, NUL counts as empty
        let c = path_complete(&root, "~/", "");
        assert!(c.results.is_empty() && !c.outside);
        let c = path_complete(&root, "src\0/..", "");
        assert!(
            !c.outside && c.results.iter().any(|e| e.name == "src"),
            "{c:?}"
        );
        let r = &path_complete(&root, "src/", "a").results[0];
        assert_eq!((r.kind, r.size), ("file", 1));
    }

    #[cfg(unix)]
    #[test]
    fn path_complete_refuses_links() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("proj");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/f.txt"), "x").unwrap();
        let out = d.path().join("elsewhere");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(&out, root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("real/f.txt"), root.join("flink")).unwrap();
        // links are never offered, and never entered
        let names: Vec<_> = path_complete(&root, "", "")
            .results
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, vec!["real"]);
        assert!(path_complete(&root, "link/", "").results.is_empty());
    }

    #[test]
    fn ranking_prefers_files_then_short_names_and_search_skips_dot_files() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("util")).unwrap();
        std::fs::create_dir_all(r.join(".hidden/deep")).unwrap();
        std::fs::write(r.join("util.rs"), "x").unwrap(); // stem == query: file beats dir
        std::fs::write(r.join(".utilrc"), "x").unwrap(); // dot file: excluded
        std::fs::write(r.join(".hidden/deep/util.txt"), "x").unwrap(); // under a dot dir: not descended
        let h = search(r, "util", Kinds::All, 10);
        let paths: Vec<_> = h.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(paths, vec!["util.rs", "util"], "{paths:?}");
        assert!(search(r, "hidden", Kinds::All, 10)
            .iter()
            .any(|x| x.path == ".hidden" && x.is_dir));
        assert!(!search(r, "util", Kinds::All, 10)
            .iter()
            .any(|x| x.path.contains("deep") || x.name == ".utilrc"));
        // equal score and kind: shorter name first
        std::fs::write(r.join("ab_long_name.md"), "x").unwrap();
        std::fs::write(r.join("ab.md"), "x").unwrap();
        let h = search(r, "ab", Kinds::Files, 10);
        assert_eq!(h[0].path, "ab.md");
        assert_eq!(h[0].size, 1);
        assert!(h[0].mtime > 0);
    }

    #[test]
    fn index_is_cached_and_invalidated() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::write(r.join("alpha.txt"), "x").unwrap();
        let (h, trunc) = search_indexed(r, "alpha", Kinds::All, 5);
        assert_eq!((h.len(), trunc), (1, false));
        let a = index_for(r);
        assert!(
            std::sync::Arc::ptr_eq(&a, &index_for(r)),
            "second call hits the cache"
        );
        std::fs::write(r.join("alpha2.txt"), "x").unwrap();
        invalidate(r);
        assert_eq!(search_indexed(r, "alpha", Kinds::All, 5).0.len(), 2);
    }

    #[test]
    fn complete_line_handles_mentions_and_paths() {
        let d = tree();
        let at = complete_line(d.path(), "look at @main");
        assert!(at.contains(&"@src/main.rs".to_string()), "{at:?}");
        assert!(
            complete_line(d.path(), "x @m").is_empty(),
            "needs two characters"
        );
        let p = complete_line(d.path(), "cat ./sr");
        assert!(
            p.is_empty() || p.iter().all(|c| c.starts_with("./")),
            "{p:?}"
        );
        assert!(complete_line(d.path(), "cat ./").contains(&"./src/".to_string()));
        assert!(complete_line(d.path(), "plain words").is_empty());
    }

    #[test]
    fn finds_mentions() {
        let m = find_mentions("see @src/main.rs, and (@a/b/) but not me@x.com or @ alone");
        let bodies: Vec<_> = m.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, vec!["src/main.rs", "a/b/"]);
    }

    #[test]
    fn expands_file_and_dir() {
        let d = tree();
        let e = expand_mentions(
            "review @src/main.rs and look in @src/deep/ then @src/main.rs.",
            d.path(),
        );
        assert_eq!(e.files.len(), 1);
        assert_eq!(e.dirs.len(), 1);
        assert!(e.text.contains("[attached_file 1] "));
        assert!(e.text.contains("[attached_folder] "));
        assert!(e.text.contains("<attached_file 1 path="));
        assert!(e.text.contains("fn main() {}"));
        // folder content is not inlined
        assert!(!e.text.contains("a = 1"));
        assert_eq!(e.text.matches("<attached_file 1").count(), 1);
    }

    #[test]
    fn leaves_unresolved_sensitive_and_binary() {
        let d = tree();
        let e = expand_mentions("x @nope.txt y @.env z @blob.bin w user@host", d.path());
        assert!(e.files.is_empty());
        assert!(e
            .text
            .starts_with("x @nope.txt y @.env z @blob.bin w user@host"));
        assert!(e.notes.iter().any(|n| n.contains("sensitive")));
        assert!(e.notes.iter().any(|n| n.contains("binary")));
    }

    #[test]
    fn truncates_large_files() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("big.txt"), "a".repeat(MAX_ATTACH_BYTES + 100)).unwrap();
        let e = expand_mentions("@big.txt", d.path());
        assert!(e.text.contains("[truncated:"));
        assert_eq!(e.files.len(), 1);
    }

    #[test]
    fn referenced_files_finds_existing() {
        let d = tree();
        let r = referenced_files("fix `src/main.rs`, also @README.md and ghost.rs", d.path());
        assert_eq!(r, vec!["src/main.rs", "README.md"]);
    }

    #[tokio::test]
    async fn tool_works() {
        let d = tree();
        let t = FileSearchTool {
            cwd: d.path().to_path_buf(),
        };
        let o = t.call(json!({"query":"main"})).await;
        assert!(!o.is_error);
        assert!(o.content.starts_with("src/main.rs"));
        assert!(t.call(json!({"query":"m"})).await.is_error);
        assert!(t
            .call(json!({"query":"zzzzzz"}))
            .await
            .content
            .contains("no matches"));
        assert_eq!(t.spec().name, "file_search");
        assert!(t.read_only());
    }
}
