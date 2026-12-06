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

fn rel_string(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Fuzzy name search under `root`. Queries shorter than [`MIN_QUERY`] return nothing.
pub fn search(root: &Path, query: &str, kinds: Kinds, limit: usize) -> Vec<Hit> {
    let q = query.trim().to_lowercase();
    if q.chars().count() < MIN_QUERY {
        return vec![];
    }
    let limit = limit.clamp(1, LIMIT_CEILING);
    let gate = Gate::new(Mode::Readonly, root);
    let start = Instant::now();
    let (mut scanned, mut dirs) = (0usize, 0usize);
    let mut hits: Vec<Hit> = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !(e.file_type().is_dir() && SKIP_DIRS.contains(&name.as_ref()))
        });
    for e in walker.flatten() {
        if e.depth() == 0 {
            continue;
        }
        if start.elapsed() > WALK_TIME_BUDGET || scanned >= WALK_MAX_SCAN || dirs >= WALK_MAX_DIRS {
            break;
        }
        let is_dir = e.file_type().is_dir();
        if is_dir {
            dirs += 1;
        }
        if !is_dir && !e.file_type().is_file() {
            continue;
        }
        scanned += 1;
        match kinds {
            Kinds::Files if is_dir => continue,
            Kinds::Dirs if !is_dir => continue,
            _ => {}
        }
        let name = e.file_name().to_string_lossy().to_string();
        let rel = rel_string(root, e.path());
        let s = fuzzy_score(&q, &name, &rel);
        if s <= 0.0 || gate.is_sensitive(e.path()) {
            continue;
        }
        hits.push(Hit {
            path: rel,
            name,
            is_dir,
            score: s,
        });
    }
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.path.len().cmp(&b.path.len()))
            .then(a.path.cmp(&b.path))
    });
    hits.truncate(limit);
    hits
}

/// One-level, shell-style completion: `prefix` like `src/ma` lists entries of `src/` starting
/// with `ma` (directories first, dirs get a trailing `/`). Relative prefixes resolve under `root`.
pub fn path_complete(root: &Path, prefix: &str) -> Vec<String> {
    let (dir_part, name_part) = match prefix.rfind('/') {
        Some(i) => (&prefix[..=i], &prefix[i + 1..]),
        None => ("", prefix),
    };
    let gate = Gate::new(Mode::Readonly, root);
    let dir = if dir_part.is_empty() {
        root.to_path_buf()
    } else {
        gate.resolve(dir_part)
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    let show_hidden = name_part.starts_with('.');
    let mut out: Vec<(bool, String)> = rd
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.starts_with(name_part) || (n.starts_with('.') && !show_hidden) {
                return None;
            }
            if gate.is_sensitive(&e.path()) {
                return None;
            }
            let is_dir = e.path().is_dir();
            Some((is_dir, n))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    out.into_iter()
        .take(LIMIT_CEILING)
        .map(|(d, n)| format!("{dir_part}{n}{}", if d { "/" } else { "" }))
        .collect()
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
        let q = q.to_string();
        let r = root.clone();
        let hits = tokio::task::spawn_blocking(move || search(&r, &q, kinds, limit))
            .await
            .unwrap_or_default();
        if hits.is_empty() {
            return ToolOutput::ok("no matches");
        }
        let lines: Vec<String> = hits
            .iter()
            .map(|h| format!("{}{}", h.path, if h.is_dir { "/" } else { "" }))
            .collect();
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
        assert_eq!(path_complete(d.path(), "s"), vec!["src/"]);
        assert_eq!(
            path_complete(d.path(), "src/"),
            vec!["src/deep/", "src/main.rs"]
        );
        assert!(path_complete(d.path(), "nope/").is_empty());
        assert!(path_complete(d.path(), ".e").is_empty()); // .env is sensitive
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
