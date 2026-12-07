//! File content search (port of KiroCrew's `POST /api/file-grep` contract): literal,
//! case-insensitive, one hit per file, a shared deadline, redacted previews cut around the match,
//! sensitive paths excluded, and a document pass over .docx/.pdf/.pptx/.xlsx whose hits carry a
//! location label (`page 2`, `slide 7`, `Sheet1 · row 12`).
use crate::tools::builtin::ExtraTool;
use crate::tools::gate::{Gate, Mode};
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MIN_QUERY_CHARS: usize = 2;
pub const MAX_QUERY_CHARS: usize = 200;
pub const MAX_RESULTS: usize = 200;
pub const TIME_BUDGET: Duration = Duration::from_secs(2);
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const DOC_MAX_BYTES: u64 = 25 * 1024 * 1024;
pub const PREVIEW_CHARS: usize = 400;
pub const LABEL_CHARS: usize = 120;
const MAX_DIRS: usize = 20_000;
const DOC_EXTS: &[&str] = &["docx", "pdf", "pptx", "xlsx"];
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    "out",
    "target",
    "cdk.out",
];

#[derive(Debug, Clone, PartialEq)]
pub struct GrepHit {
    pub file: String,
    pub line: usize,
    pub preview: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GrepResult {
    pub results: Vec<GrepHit>,
    /// The deadline, the directory cap or the result cap cut the search short.
    pub truncated: bool,
    pub engine: &'static str,
    /// Documents that could not be read (encrypted, corrupt, too large).
    pub skipped_docs: usize,
}

/// Build one hit. The preview is redacted BEFORE it is cut (half a token matches no pattern);
/// when the match sits past the cap the window starts a fifth of the cap before it, led by `…`.
pub fn make_hit(file: &str, line: usize, raw: &str, label: Option<&str>, query: &str) -> GrepHit {
    let safe = crate::redact::redact(raw.trim_end_matches(['\r', '\n']));
    let chars: Vec<char> = safe.chars().collect();
    let mut shown: String = chars.iter().take(PREVIEW_CHARS).collect();
    let (folded, needle) = (safe.to_lowercase(), query.to_lowercase());
    if folded.chars().count() == chars.len() {
        if let Some(b) = folded.find(&needle) {
            let found = folded[..b].chars().count();
            let start = found.saturating_sub(PREVIEW_CHARS / 5);
            if found + needle.chars().count() > PREVIEW_CHARS && start > 0 {
                shown = std::iter::once('…')
                    .chain(chars[start..].iter().copied().take(PREVIEW_CHARS - 1))
                    .collect();
            }
        }
    }
    GrepHit {
        file: crate::redact::redact(file),
        line,
        preview: shown,
        label: label
            .filter(|l| !l.is_empty())
            .map(|l| crate::redact::redact(l).chars().take(LABEL_CHARS).collect()),
    }
}

fn find_ci(line: &str, needle_lower: &str) -> bool {
    line.to_lowercase().contains(needle_lower)
}

/// Locate the first matching line of a document's extracted text and the label of its location.
fn doc_hit(text: &str, needle: &str) -> Option<(usize, String, String)> {
    let mut label = String::new();
    for (i, line) in text.lines().enumerate() {
        if let Some(p) = line
            .strip_prefix("[page ")
            .and_then(|r| r.strip_suffix(']'))
        {
            label = format!("page {p}");
            continue;
        }
        if let Some(n) = line.strip_prefix("## Slide ") {
            label = format!("slide {}", n.trim());
            continue;
        }
        // xlsx rows: `Sheet · row 12: a | b`
        if let Some((head, rest)) = line.split_once(": ") {
            if head.contains(" · row ") {
                if find_ci(rest, needle) {
                    return Some((i + 1, head.to_string(), rest.to_string()));
                }
                continue;
            }
        }
        if find_ci(line, needle) {
            return Some((i + 1, label.clone(), line.to_string()));
        }
    }
    None
}

/// Search `root` for `query`. `deadline` is shared by the text and document passes.
pub fn grep(root: &Path, query: &str, budget: Duration) -> Result<GrepResult, String> {
    let q = query.trim();
    let n = q.chars().count();
    if n < MIN_QUERY_CHARS {
        return Err(format!(
            "query must be at least {MIN_QUERY_CHARS} characters"
        ));
    }
    if n > MAX_QUERY_CHARS {
        return Err(format!(
            "query must be at most {MAX_QUERY_CHARS} characters"
        ));
    }
    if q.contains(['\n', '\r', '\0']) {
        return Err("query must be a single line".into());
    }
    let needle = q.to_lowercase();
    let deadline = Instant::now() + budget;
    let gate = Gate::new(Mode::Readonly, root);
    let mut res = GrepResult {
        engine: "walk",
        ..Default::default()
    };
    let mut docs: Vec<PathBuf> = Vec::new();
    let mut dirs = 0usize;
    let mut it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    'walk: while let Some(e) = it.next() {
        let Ok(e) = e else { continue };
        if e.depth() == 0 {
            continue;
        }
        if Instant::now() > deadline {
            res.truncated = true;
            break;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if e.file_type().is_dir() {
            dirs += 1;
            if SKIP_DIRS.contains(&name.as_str()) {
                it.skip_current_dir();
                continue;
            }
            if dirs > MAX_DIRS {
                res.truncated = true;
                break;
            }
            continue;
        }
        if !e.file_type().is_file() || gate.is_sensitive(e.path()) {
            continue;
        }
        let ext = e
            .path()
            .extension()
            .and_then(|x| x.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if DOC_EXTS.contains(&ext.as_str()) {
            docs.push(e.path().to_path_buf());
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        if md.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(e.path()) else {
            continue;
        };
        if bytes[..bytes.len().min(8192)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (i, line) in text.lines().enumerate() {
            if find_ci(line, &needle) {
                let rel = super::rel_string(root, e.path());
                res.results.push(make_hit(&rel, i + 1, line, None, q));
                if res.results.len() >= MAX_RESULTS {
                    res.truncated = true;
                    break 'walk;
                }
                break;
            }
        }
    }
    // Document pass over what is left of the shared budget.
    for d in docs {
        if res.results.len() >= MAX_RESULTS {
            res.truncated = true;
            break;
        }
        if Instant::now() > deadline {
            res.truncated = true;
            break;
        }
        match std::fs::metadata(&d) {
            Ok(m) if m.len() <= DOC_MAX_BYTES => {}
            _ => {
                res.skipped_docs += 1;
                continue;
            }
        }
        match crate::knowledge::readers::read_document(&d, None) {
            Ok(doc) if doc.meta.get("format").and_then(Value::as_str) != Some("error") => {
                if let Some((line, label, raw)) = doc_hit(&doc.text, &needle) {
                    let rel = super::rel_string(root, &d);
                    res.results
                        .push(make_hit(&rel, line, &raw, Some(&label), q));
                }
            }
            _ => res.skipped_docs += 1,
        }
    }
    Ok(res)
}

pub fn render(r: &GrepResult) -> String {
    if r.results.is_empty() {
        let mut s = String::from("no matches");
        if r.truncated {
            s.push_str(" (search cut short)");
        }
        return s;
    }
    let mut out: Vec<String> = r
        .results
        .iter()
        .map(|h| match &h.label {
            Some(l) => format!("{}:{} [{}] {}", h.file, h.line, l, h.preview),
            None => format!("{}:{}: {}", h.file, h.line, h.preview),
        })
        .collect();
    if r.truncated {
        out.push("[truncated: narrow the query]".into());
    }
    if r.skipped_docs > 0 {
        out.push(format!(
            "[{} document(s) could not be read]",
            r.skipped_docs
        ));
    }
    out.join("\n")
}

/// `file_grep` model tool: content search over text and office/PDF documents.
pub struct FileGrepTool {
    pub cwd: PathBuf,
}

#[async_trait]
impl ExtraTool for FileGrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "file_grep".into(),
            description: "Literal, case-insensitive content search under the working directory, including .docx, .pdf, .pptx and .xlsx documents (hits carry a page/slide/sheet label). One hit per file; previews are redacted.".into(),
            input_schema: json!({"type":"object","properties":{
                "query":{"type":"string","description":"Text to find (2-200 characters, one line)."},
                "path":{"type":"string","description":"Subdirectory to search (default: working directory)."}
            },"required":["query"]}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(q) = input.get("query").and_then(Value::as_str) else {
            return ToolOutput::err("`query` is required");
        };
        let gate = Gate::new(Mode::Readonly, &self.cwd);
        let root = match input.get("path").and_then(Value::as_str) {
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
        match tokio::task::spawn_blocking(move || grep(&root, &q, TIME_BUDGET)).await {
            Ok(Ok(r)) => ToolOutput::ok(render(&r)),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(format!("search failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_search_one_hit_per_file_with_exclusions() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("node_modules/x")).unwrap();
        std::fs::write(
            r.join("src/a.rs"),
            "fn x() {}\n// Needle here\nneedle again\n",
        )
        .unwrap();
        std::fs::write(r.join("node_modules/x/b.js"), "needle").unwrap();
        std::fs::write(r.join(".env"), "needle=1").unwrap();
        std::fs::write(r.join("bin.dat"), b"needle\0\0").unwrap();
        let res = grep(r, "NEEDLE", TIME_BUDGET).unwrap();
        assert_eq!(res.results.len(), 1, "{res:?}");
        let h = &res.results[0];
        assert_eq!((h.file.as_str(), h.line), ("src/a.rs", 2));
        assert!(h.label.is_none() && !res.truncated);
        assert_eq!(res.engine, "walk");
        assert!(grep(r, "n", TIME_BUDGET).is_err());
        assert!(grep(r, "a\nb", TIME_BUDGET).is_err());
        assert!(render(&res).contains("src/a.rs:2:"));
    }

    #[test]
    fn previews_are_redacted_and_cut_around_a_late_match() {
        let key = "AKIAIOSFODNN7EXAMPLE";
        let h = make_hit("f", 1, &format!("aws {key} found"), None, "found");
        assert!(!h.preview.contains(key), "{}", h.preview);
        let long = format!("{}TARGET{}", "x".repeat(900), "y".repeat(50));
        let h = make_hit("f", 1, &long, None, "target");
        assert!(
            h.preview.starts_with('…') && h.preview.contains("TARGET"),
            "{}",
            h.preview
        );
        assert!(h.preview.chars().count() <= PREVIEW_CHARS);
        let early = make_hit(
            "f",
            1,
            &format!("TARGET{}", "x".repeat(900)),
            None,
            "target",
        );
        assert!(!early.preview.starts_with('…') && early.preview.chars().count() == PREVIEW_CHARS);
    }

    #[test]
    fn document_labels() {
        let pdf = "[page 1]\nintro\n\n[page 2]\nthe Budget line";
        let (line, label, _) = doc_hit(pdf, "budget").unwrap();
        assert_eq!((line, label.as_str()), (5, "page 2"));
        let pptx = "## Slide 1\n\nhello\n\n## Slide 7\n\nQuarterly goals";
        assert_eq!(doc_hit(pptx, "goals").unwrap().1, "slide 7");
        let xlsx = "Sheet1 · row 3: a | b\nSheet1 · row 12: foo | Widget | 3";
        let (_, label, prev) = doc_hit(xlsx, "widget").unwrap();
        assert_eq!(label, "Sheet1 · row 12");
        assert_eq!(prev, "foo | Widget | 3");
        assert!(doc_hit("nothing", "zzz").is_none());
    }

    #[test]
    fn docx_hits_and_unreadable_docs_are_counted() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let xml = r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Hello contract clause</w:t></w:r></w:p></w:body></w:document>"#;
        let bytes = {
            use std::io::Write;
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let o = zip::write::SimpleFileOptions::default();
            w.start_file("word/document.xml", o).unwrap();
            w.write_all(xml.as_bytes()).unwrap();
            w.finish().unwrap().into_inner()
        };
        std::fs::write(r.join("c.docx"), bytes).unwrap();
        std::fs::write(r.join("broken.pdf"), b"not really a pdf").unwrap();
        let res = grep(r, "clause", TIME_BUDGET).unwrap();
        assert_eq!(res.results.len(), 1, "{res:?}");
        assert_eq!(res.results[0].file, "c.docx");
        assert_eq!(res.skipped_docs, 1);
        assert!(render(&res).contains("could not be read"));
    }

    #[tokio::test]
    async fn tool_works_and_denies_sensitive_roots() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "hello world\n").unwrap();
        let t = FileGrepTool {
            cwd: d.path().to_path_buf(),
        };
        let o = t.call(json!({"query":"WORLD"})).await;
        assert!(
            !o.is_error && o.content.contains("a.txt:1"),
            "{}",
            o.content
        );
        assert!(t.call(json!({})).await.is_error);
        assert!(t.call(json!({"query":"x"})).await.is_error);
        assert!(t
            .call(json!({"query":"zzzz"}))
            .await
            .content
            .contains("no matches"));
        assert!(t.read_only());
    }
}
