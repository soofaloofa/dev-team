//! Steering files (port of KiroCrew `steering-and-hooks.md` / `steering-viewer.md` /
//! `folder_steering.py`).
//!
//! Steering files are markdown rules loaded into the system prompt. Roots:
//! `~/.kiro/steering/**/*.md` (global), `<project>/.kiro/steering/**/*.md` (workspace) and the
//! native `<dev-team home>/steering/**/*.md`. Front matter declares delivery:
//!
//! * `inclusion: always` (default; absent or unrecognised) - body inlined every session.
//! * `inclusion: fileMatch` + `fileMatchPattern: <glob>` - inlined when a file the user referenced
//!   in the prompt matches the glob.
//! * `inclusion: auto` - only a name/description index entry; the model reads the file on demand.
//! * `inclusion: manual` - withheld unless the prompt names it as `#<name>` (Kiro's convention).
//!
//! Bounds: at most 500 files, 256 KiB per document, a fixed character cap on the section, and
//! symlinks leaving their root are not followed. Anything cut is named in an omission notice.
use crate::filesearch;
use crate::tools::gate::{Gate, Mode};
use std::path::{Path, PathBuf};

pub const MAX_FILES: usize = 500;
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Fixed, window-independent allowance for the steering section.
pub const SECTION_CAP: usize = 24_000;
const MAX_ENTRIES: usize = 4096;

pub const HEADER: &str =
    "[STEERING - standing rules for this project and user. Follow these as you would project instructions.]";
pub const FOOTER: &str = "[END STEERING]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inclusion {
    Always,
    FileMatch,
    Manual,
    Auto,
}

impl Inclusion {
    /// Case-insensitive; absent or unrecognised reads as `Always` (Kiro's documented default).
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "manual" => Inclusion::Manual,
            "auto" => Inclusion::Auto,
            "filematch" => Inclusion::FileMatch,
            _ => Inclusion::Always,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrontMatter {
    pub inclusion: Option<String>,
    pub file_match_pattern: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SteeringDoc {
    pub path: PathBuf,
    /// Label root: `user`, `workspace` or `home`.
    pub scope: &'static str,
    pub name: String,
    pub description: String,
    pub inclusion: Inclusion,
    pub pattern: Option<String>,
    /// Body with front matter stripped.
    pub body: String,
    /// True when the file was cut at [`MAX_FILE_BYTES`].
    pub truncated: bool,
}

fn strip_quotes(v: &str) -> String {
    let v = v.trim();
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) {
            // closing quote: the last one before an optional ` # comment`
            let head = match v.find(&format!("{q} #")) {
                Some(i) => &v[..=i],
                None => v,
            };
            if head.len() >= 2 && head.ends_with(q) {
                return head[1..head.len() - 1].replace(&format!("{q}{q}"), &q.to_string());
            }
        }
    }
    // an unquoted scalar ends at an inline ` #` comment
    match v.find(" #") {
        Some(i) => v[..i].trim().to_string(),
        None => v.to_string(),
    }
}

/// Split `text` into front matter fields and body. Line-wise, single-line scalars only (the
/// steering dialect). A leading BOM is dropped and CRLF normalised first; an unterminated fence
/// is not front matter.
pub fn split_frontmatter(text: &str) -> (FrontMatter, String) {
    let text = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut fm = FrontMatter::default();
    if !text.starts_with("---\n") {
        return (fm, text);
    }
    let rest = &text[4..];
    let mut offset = 0usize;
    let mut closed = None;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            closed = Some(offset + line.len());
            break;
        }
        offset += line.len();
    }
    let Some(end) = closed else {
        return (fm, text);
    };
    for line in rest[..offset].lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = strip_quotes(v);
        match k.trim() {
            "inclusion" => fm.inclusion = Some(v),
            "fileMatchPattern" => fm.file_match_pattern = Some(v),
            "name" => fm.name = Some(v),
            "description" => fm.description = Some(v),
            _ => {}
        }
    }
    (fm, rest[end..].to_string())
}

/// First non-blank body line, `#` heading marks removed: what the index shows when no
/// `description` is declared (taken from the BODY, never the raw head).
fn body_summary(body: &str) -> String {
    body.lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

pub fn parse_doc(path: &Path, scope: &'static str, raw: &str, truncated: bool) -> SteeringDoc {
    let (fm, body) = split_frontmatter(raw);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut inclusion = fm
        .inclusion
        .as_deref()
        .map(Inclusion::parse)
        .unwrap_or(Inclusion::Always);
    // A truncated read whose fence opened but never closed: the parser saw no fields at all, so
    // an unknown inclusion must not be treated as `always`.
    if truncated && fm.inclusion.is_none() && raw.trim_start_matches('\u{feff}').starts_with("---")
    {
        inclusion = Inclusion::Manual;
    }
    let description = fm
        .description
        .clone()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| body_summary(&body));
    SteeringDoc {
        path: path.to_path_buf(),
        scope,
        name: fm.name.filter(|n| !n.is_empty()).unwrap_or(stem),
        description,
        inclusion,
        pattern: fm.file_match_pattern.filter(|p| !p.is_empty()),
        body,
        truncated,
    }
}

/// The steering roots for a session, in load order: global, native home, then workspace.
pub fn roots(cwd: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut v = Vec::new();
    if let Some(h) = dirs::home_dir() {
        v.push(("user", h.join(".kiro").join("steering")));
    }
    v.push(("home", crate::paths::home().join("steering")));
    v.push(("workspace", cwd.join(".kiro").join("steering")));
    v
}

#[derive(Debug, Default, PartialEq)]
pub struct Collection {
    pub docs: Vec<SteeringDoc>,
    /// Human notes about ceilings that fired.
    pub omissions: Vec<String>,
    /// Entries refused by the admission gate (sensitive target): `(scope, link path)`. Listed
    /// as `readable: false`, never read.
    pub blocked: Vec<(String, PathBuf)>,
}

fn is_within(p: &Path, root: &Path) -> bool {
    p.starts_with(root)
}

/// Walk one root for `*.md` documents. A symlinked document is admitted only when its resolved
/// target stays under the root; sensitive targets are never read.
fn collect_root(
    scope: &'static str,
    root: &Path,
    cwd: &Path,
    out: &mut Collection,
    seen: &mut Vec<PathBuf>,
) {
    let Ok(root_real) = root.canonicalize() else {
        return;
    };
    if !root_real.is_dir() {
        return;
    }
    let gate = Gate::new(Mode::Readonly, cwd);
    let mut entries = 0usize;
    let walker = walkdir::WalkDir::new(&root_real)
        .follow_links(true)
        .sort_by_file_name();
    for e in walker.into_iter().flatten() {
        entries += 1;
        if entries > MAX_ENTRIES {
            out.omissions.push(format!(
                "{} entries under {} were not examined (entry ceiling {MAX_ENTRIES})",
                "remaining",
                root.display()
            ));
            return;
        }
        if !e.file_type().is_file() || e.path().extension().and_then(|x| x.to_str()) != Some("md") {
            continue;
        }
        let Ok(real) = e.path().canonicalize() else {
            continue;
        };
        if !is_within(&real, &root_real) || seen.contains(&real) {
            continue;
        }
        // The dev-team home is gate-sensitive as a whole; its steering dir is the one exception.
        let home_steering = crate::paths::home().join("steering").canonicalize().ok();
        let sensitive =
            gate.is_sensitive(&real) && !home_steering.is_some_and(|h| real.starts_with(h));
        if sensitive {
            out.blocked
                .push((scope.to_string(), e.path().to_path_buf()));
            continue;
        }
        if out.docs.len() >= MAX_FILES {
            out.omissions.push(format!(
                "more than {MAX_FILES} steering files; the rest were not loaded"
            ));
            return;
        }
        let Ok(bytes) = std::fs::read(&real) else {
            continue;
        };
        let truncated = bytes.len() > MAX_FILE_BYTES;
        let cut = bytes.len().min(MAX_FILE_BYTES);
        let raw = String::from_utf8_lossy(&bytes[..cut]).to_string();
        seen.push(real.clone());
        out.docs.push(parse_doc(&real, scope, &raw, truncated));
    }
}

pub fn collect(cwd: &Path) -> Collection {
    collect_roots(&roots(cwd), cwd)
}

pub fn collect_roots(roots: &[(&'static str, PathBuf)], cwd: &Path) -> Collection {
    let mut out = Collection::default();
    let mut seen = Vec::new();
    for (scope, r) in roots {
        collect_root(scope, r, cwd, &mut out, &mut seen);
    }
    out
}

/// Does `pattern` (one glob, or several separated by `,`) match any of `files`? A pattern with no
/// `/` also matches basenames, as Kiro does (`*.rs` meets `src/a.rs`).
pub fn pattern_matches(pattern: &str, files: &[String]) -> bool {
    for pat in split_patterns(pattern) {
        let Ok(g) = globset::GlobBuilder::new(&pat)
            .literal_separator(false)
            .build()
        else {
            continue;
        };
        let m = g.compile_matcher();
        let bare = !pat.contains('/');
        for f in files {
            let f = f.trim_start_matches("./");
            if m.is_match(f) {
                return true;
            }
            if bare {
                if let Some(base) = f.rsplit('/').next() {
                    if m.is_match(base) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Split on commas outside `{...}` groups.
fn split_patterns(p: &str) -> Vec<String> {
    let (mut out, mut cur, mut depth) = (Vec::new(), String::new(), 0i32);
    for c in p.chars() {
        match c {
            '{' => {
                depth += 1;
                cur.push(c)
            }
            '}' => {
                depth -= 1;
                cur.push(c)
            }
            ',' if depth <= 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out.retain(|s| !s.is_empty());
    out
}

/// `#name` references in `text` that explicitly pull in `manual` documents.
fn manual_refs(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter_map(|t| t.strip_prefix('#'))
        .map(|t| {
            t.trim_end_matches(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn label(d: &SteeringDoc, cwd: &Path) -> String {
    d.path
        .strip_prefix(cwd)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| d.path.display().to_string())
}

fn document_block(d: &SteeringDoc, cwd: &Path) -> String {
    format!("# {}\n{}", label(d, cwd), d.body.trim())
}

/// What the plan delivers for one turn.
#[derive(Debug, Default, PartialEq)]
pub struct Plan<'a> {
    pub inline: Vec<&'a SteeringDoc>,
    pub index: Vec<&'a SteeringDoc>,
}

/// Apply the inclusion rules. `files` are project-relative files the prompt references;
/// `query` is the raw user text (scanned for `#name` manual references).
pub fn plan<'a>(docs: &'a [SteeringDoc], files: &[String], query: &str) -> Plan<'a> {
    let refs = manual_refs(query);
    let mut p = Plan::default();
    for d in docs {
        match d.inclusion {
            Inclusion::Always => p.inline.push(d),
            Inclusion::FileMatch => {
                if let Some(pat) = &d.pattern {
                    if pattern_matches(pat, files) {
                        p.inline.push(d);
                    }
                }
            }
            Inclusion::Manual => {
                let stem = d.path.file_stem().map(|s| s.to_string_lossy().to_string());
                if refs
                    .iter()
                    .any(|r| *r == d.name || Some(r) == stem.as_ref())
                {
                    p.inline.push(d);
                }
            }
            Inclusion::Auto => p.index.push(d),
        }
    }
    p
}

/// Render the section bounded by `max_chars`. Notices are reserved first; documents then fill the
/// remainder in order, the last one cut with a marker; what did not fit is counted in a notice.
pub fn render(plan: &Plan, cwd: &Path, omissions: &[String], max_chars: usize) -> Option<String> {
    if plan.inline.is_empty() && plan.index.is_empty() && omissions.is_empty() {
        return None;
    }
    let mut notices: Vec<String> = omissions
        .iter()
        .map(|o| format!("[STEERING OMISSION: {o}. The standards above are incomplete.]"))
        .collect();
    let mut index = String::new();
    if !plan.index.is_empty() {
        index.push_str(
            "Optional steering (read the file with read_file when its description matches the task):\n",
        );
        for d in &plan.index {
            index.push_str(&format!(
                "- {}: {} ({})\n",
                d.name,
                d.description.replace('\n', " "),
                d.path.display()
            ));
        }
    }
    let frame = HEADER.len() + FOOTER.len() + 4;
    let reserved: usize = notices.iter().map(|n| n.len() + 2).sum::<usize>() + index.len() + frame;
    let mut room = max_chars.saturating_sub(reserved);
    let mut blocks: Vec<String> = Vec::new();
    let (mut dropped, mut cut) = (0usize, 0usize);
    for d in &plan.inline {
        let mut b = document_block(d, cwd);
        if d.truncated {
            b.push_str("\n...[document cut short at 256 KiB]");
            cut += 1;
        }
        let len = b.chars().count() + 2;
        if len <= room {
            room -= len;
            blocks.push(b);
        } else if room > 200 {
            let keep: String = b.chars().take(room - 60).collect();
            blocks.push(format!(
                "{keep}\n...[document cut short: {} characters omitted]",
                b.chars().count() - keep.chars().count()
            ));
            cut += 1;
            room = 0;
        } else {
            dropped += 1;
        }
    }
    if cut > 0 || dropped > 0 {
        let mut parts = vec![];
        if cut > 0 {
            parts.push(format!("{cut} document(s) cut short"));
        }
        if dropped > 0 {
            parts.push(format!("{dropped} more document(s) not loaded"));
        }
        notices.push(format!(
            "[STEERING OMISSION: {} -- the steering section is capped at {max_chars} characters. The standards above are incomplete.]",
            parts.join(" and ")
        ));
    }
    let mut out = String::from(HEADER);
    out.push('\n');
    if !blocks.is_empty() {
        out.push_str(&blocks.join("\n\n"));
        out.push('\n');
    }
    if !index.is_empty() {
        out.push('\n');
        out.push_str(&index);
    }
    for n in &notices {
        out.push_str(n);
        out.push('\n');
    }
    out.push_str(FOOTER);
    Some(out)
}

/// The steering section for a turn, or `None` when there is nothing to say.
pub fn section(cwd: &Path, query: &str) -> Option<String> {
    section_for(&roots(cwd), cwd, query)
}

pub fn section_for(roots: &[(&'static str, PathBuf)], cwd: &Path, query: &str) -> Option<String> {
    let c = collect_roots(roots, cwd);
    if c.docs.is_empty() && c.omissions.is_empty() {
        return None;
    }
    let files = filesearch::referenced_files(query, cwd);
    let p = plan(&c.docs, &files, query);
    render(&p, cwd, &c.omissions, SECTION_CAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, s: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, Vec<(&'static str, PathBuf)>) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join(".kiro/steering");
        write(&r, "always.md", "# Always\nUse tabs.\n");
        write(&r, "nofm.md", "no front matter rule\n");
        write(
            &r,
            "rust.md",
            "---\ninclusion: fileMatch\nfileMatchPattern: \"*.rs\"\n---\nRust rule\n",
        );
        write(
            &r,
            "manual.md",
            "---\ninclusion: manual\n---\nManual rule\n",
        );
        write(
            &r,
            "auto.md",
            "---\ninclusion: AUTO # why\nname: api\ndescription: API conventions\n---\nBig body\n",
        );
        write(
            &r,
            "sub/odd.md",
            "---\ninclusion: bogus\n---\nOdd mode is always\n",
        );
        write(&r, "ignored.txt", "nope");
        let roots = vec![("workspace", r)];
        (d, roots)
    }

    #[test]
    fn frontmatter_parsing() {
        let (fm, body) = split_frontmatter(
            "\u{feff}---\r\ninclusion: 'manual' # c\r\nname: x\r\n---\r\nbody\r\n",
        );
        assert_eq!(fm.inclusion.as_deref(), Some("manual"));
        assert_eq!(fm.name.as_deref(), Some("x"));
        assert_eq!(body, "body\n");
        let (fm, body) = split_frontmatter("---\ninclusion: manual\nno close\n");
        assert!(fm.inclusion.is_none());
        assert!(body.starts_with("---"));
        assert_eq!(Inclusion::parse("FILEMATCH"), Inclusion::FileMatch);
        assert_eq!(Inclusion::parse(""), Inclusion::Always);
    }

    #[test]
    fn plan_applies_inclusion_rules() {
        let (d, roots) = fixture();
        let c = collect_roots(&roots, d.path());
        assert_eq!(c.docs.len(), 6);
        let p = plan(&c.docs, &[], "hello");
        let names: Vec<_> = p.inline.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["always", "nofm", "odd"]);
        assert_eq!(p.index.len(), 1);
        assert_eq!(p.index[0].name, "api");
        // fileMatch fires on a referenced .rs file
        let p = plan(&c.docs, &["src/a.rs".into()], "hello");
        assert!(p.inline.iter().any(|d| d.name == "rust"));
        // manual fires on #name
        let p = plan(&c.docs, &[], "please follow #manual.");
        assert!(p.inline.iter().any(|d| d.name == "manual"));
    }

    #[test]
    fn section_renders_and_strips_front_matter() {
        let (d, roots) = fixture();
        write(d.path(), "src/a.rs", "fn a() {}");
        let s = section_for(&roots, d.path(), "edit @src/a.rs").unwrap();
        assert!(s.starts_with(HEADER) && s.ends_with(FOOTER));
        assert!(s.contains("Use tabs."));
        assert!(s.contains("Rust rule"));
        assert!(!s.contains("fileMatchPattern"));
        assert!(!s.contains("Manual rule"));
        assert!(!s.contains("Big body"));
        assert!(s.contains("- api: API conventions"));
        let s2 = section_for(&roots, d.path(), "hi").unwrap();
        assert!(!s2.contains("Rust rule"));
    }

    #[test]
    fn glob_matching() {
        let f = vec!["src/deep/a.ts".to_string()];
        assert!(pattern_matches("*.ts", &f));
        assert!(pattern_matches("src/**/*.ts", &f));
        assert!(pattern_matches("**/*.{ts,tsx}", &f));
        assert!(pattern_matches("*.rs, *.ts", &f));
        assert!(!pattern_matches("*.rs", &f));
        assert!(!pattern_matches("lib/*.ts", &f));
    }

    #[test]
    fn cap_cuts_and_notices() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("st");
        write(&r, "a.md", &"x".repeat(5000));
        write(&r, "b.md", &"y".repeat(5000));
        let roots = vec![("workspace", r)];
        let c = collect_roots(&roots, d.path());
        let p = plan(&c.docs, &[], "");
        let s = render(&p, d.path(), &c.omissions, 3000).unwrap();
        assert!(s.contains("STEERING OMISSION"));
        assert!(s.contains("cut short"));
        assert!(s.chars().count() <= 3300);
    }

    #[test]
    fn file_size_and_symlink_bounds() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("st");
        write(&r, "big.md", &"z".repeat(MAX_FILE_BYTES + 1000));
        let outside = d.path().join("outside.md");
        std::fs::write(&outside, "secret outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, r.join("link.md")).unwrap();
        let c = collect_roots(&[("workspace", r)], d.path());
        assert_eq!(c.docs.len(), 1);
        assert!(c.docs[0].truncated);
        assert!(c.docs[0].body.len() <= MAX_FILE_BYTES);
    }

    #[test]
    fn missing_roots_yield_none() {
        let d = tempfile::tempdir().unwrap();
        assert!(section_for(&[("workspace", d.path().join("none"))], d.path(), "x").is_none());
    }

    #[test]
    fn unterminated_fence_in_truncated_read_is_not_always() {
        let d = parse_doc(Path::new("/x/a.md"), "workspace", "---\nlong", true);
        assert_eq!(d.inclusion, Inclusion::Manual);
    }
}
