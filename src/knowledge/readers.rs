//! File readers, folder discovery and single-page URL fetch.
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

pub const HARD_SKIP_DIRS: &[&str] = &[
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
pub const DEFAULT_MAX_FILES: usize = 5000;
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;

pub const SUPPORTED: &[&str] = &[
    "md", "markdown", "txt", "rst", "org", "adoc", "asciidoc", "json", "jsonl", "ndjson", "yaml",
    "yml", "toml", "csv", "tsv", "log", "html", "htm", "phtml", "xml", "ini", "cfg", "rs", "py",
    "js", "jsx", "ts", "tsx", "go", "java", "kt", "kts", "c", "h", "cc", "cpp", "hpp", "rb", "sh",
    "bash", "zsh", "ps1", "psm1", "sql", "swift", "cs", "php", "scala", "tf", "css", "pdf", "docx",
    "pptx", "xlsx", "msg",
];

/// Basenames (case-insensitive globs) that are never documents: OS junk, editor/Office lock
/// files, partial downloads and dependency lock files.
pub const DEFAULT_IGNORE_GLOBS: &[&str] = &[
    "._*",
    ".ds_store",
    "~$*",
    ".~lock.*",
    "thumbs.db",
    "desktop.ini",
    "*.tmp",
    "*.temp",
    "*.swp",
    "*.swo",
    "*~",
    ".#*",
    "*.crdownload",
    "*.part",
    "*.partial",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
    "poetry.lock",
    "uv.lock",
    "pipfile.lock",
    "cargo.lock",
    "gemfile.lock",
    "composer.lock",
    "packages.lock.json",
    "gradle.lockfile",
    "flake.lock",
];

fn default_ignore_set() -> &'static globset::GlobSet {
    static S: std::sync::OnceLock<globset::GlobSet> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        let mut b = globset::GlobSetBuilder::new();
        for g in DEFAULT_IGNORE_GLOBS {
            if let Ok(g) = globset::GlobBuilder::new(g)
                .literal_separator(false)
                .build()
            {
                b.add(g);
            }
        }
        b.build().unwrap_or_else(|_| globset::GlobSet::empty())
    })
}

/// True for a basename the default ignore globs exclude (matched case-insensitively).
pub fn default_ignored(name: &str) -> bool {
    default_ignore_set().is_match(name.to_ascii_lowercase())
}

fn sensitive_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n == ".env" {
        return true;
    }
    if n.starts_with(".env.") {
        return ![".example", ".sample", ".template", ".dist"]
            .iter()
            .any(|s| n.ends_with(s));
    }
    n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.ends_with(".pem")
        || n.ends_with(".key")
}

/// Credential-bearing names and directories an agent-driven ingest must never read.
pub fn path_sensitive(p: &Path) -> bool {
    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    sensitive_name(&name)
        || real.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(".ssh" | ".aws" | ".gnupg" | ".kube")
            )
        })
        || real.starts_with(crate::paths::home())
}

pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SUPPORTED.contains(&e.to_ascii_lowercase().as_str()))
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Read a supported file as text (HTML is stripped to its text; Office/PDF/msg are extracted).
pub fn read_file(path: &Path) -> Result<String> {
    read_document(path, None).map(|d| d.text)
}

/// Read a file into text plus metadata. `adoc_allowed` is the set of canonical paths the folder
/// scan selected; `include::` directives are expanded only when it is given.
pub fn read_document(
    path: &Path,
    adoc_allowed: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Result<super::formats::Doc> {
    use super::formats as f;
    let md = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if md.len() > MAX_FILE_BYTES {
        bail!("{} is too large ({} bytes)", path.display(), md.len());
    }
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let ext = ext_of(path);
    let size = md.len();
    let binary = |r: Result<f::Doc>, hint: &str| -> Result<f::Doc> {
        Ok(match r {
            Ok(d) => d,
            Err(e) => f::error_doc(path, size, &e.to_string(), hint),
        })
    };
    match ext.as_str() {
        "docx" => {
            return binary(
                f::read_docx(path, bytes),
                "Re-save the file as a valid .docx.",
            )
        }
        "pptx" => {
            return binary(
                f::read_pptx(path, bytes),
                "Re-save the file as a valid .pptx.",
            )
        }
        "xlsx" => {
            return binary(
                f::read_xlsx(path, bytes),
                "Re-save the file as a valid .xlsx.",
            )
        }
        "pdf" => {
            return binary(
                f::read_pdf(path, bytes),
                "Scanned or encrypted PDFs have no extractable text; export a text PDF or run OCR.",
            )
        }
        "msg" => {
            return binary(
                f::read_msg(path, bytes),
                "Export the message as .eml or text.",
            )
        }
        _ => {}
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("{} is not valid UTF-8 text", path.display()))?;
    let mut meta = serde_json::Map::new();
    let format = match ext.as_str() {
        "html" | "htm" | "phtml" => "html",
        "adoc" | "asciidoc" => "asciidoc",
        "md" | "markdown" => "markdown",
        _ => "text",
    };
    meta.insert("format".into(), serde_json::json!(format));
    meta.insert(
        "title".into(),
        serde_json::json!(path.file_stem().map(|s| s.to_string_lossy().to_string())),
    );
    meta.insert("file_size".into(), serde_json::json!(size));
    meta.insert("extension".into(), serde_json::json!(ext));
    let text = match format {
        "html" => html_to_text(&text),
        "asciidoc" => match adoc_allowed {
            Some(allowed) => f::expand_adoc(path, &text, allowed).0,
            None => text,
        },
        _ => text,
    };
    Ok(f::Doc {
        text,
        meta: serde_json::Value::Object(meta),
    })
}

/// Per-source walk options (stored in the source's properties).
#[derive(Debug, Clone, Default)]
pub struct WalkOpts {
    /// fnmatch-style globs (`*` crosses `/`) against the `/`-separated relative path.
    pub ignore_patterns: Vec<String>,
    /// Lower-case extensions without the dot; `None` = every supported extension.
    pub include_extensions: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct Walk {
    /// Newest-first, capped at `max_files`.
    pub files: Vec<PathBuf>,
    /// Every selected file's relative path, pre-cap (deletion detection uses this).
    pub all: std::collections::BTreeSet<String>,
    /// Directories (relative) or files the walk could not list/stat: their rows are kept.
    pub unlisted: Vec<String>,
    /// Relative paths excluded only by `ignore_patterns`: indexed rows are kept, not updated.
    pub pattern_ignored: std::collections::BTreeSet<String>,
}

fn rel_posix(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// Walk `root` applying every rule: hard-skip and dot directories pruned, default ignore globs,
/// `.dtignore`/`.kiroignore`, per-source patterns and extension filter, sensitive names, size.
pub fn walk(root: &Path, max_files: usize, opts: &WalkOpts) -> Walk {
    let rules = super::ignore::IgnoreRules::load(root);
    let pats: Vec<globset::GlobMatcher> = opts
        .ignore_patterns
        .iter()
        .filter_map(|p| {
            globset::GlobBuilder::new(p)
                .literal_separator(false)
                .build()
                .ok()
        })
        .map(|g| g.compile_matcher())
        .collect();
    let exts: Option<Vec<String>> = opts.include_extensions.as_ref().map(|v| {
        v.iter()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .collect()
    });
    let mut out = Walk::default();
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let n = e.file_name().to_string_lossy();
            if e.file_type().is_dir() {
                if HARD_SKIP_DIRS.contains(&n.as_ref()) || n.starts_with('.') {
                    return false;
                }
                return !rules.is_ignored(&rel_posix(root, e.path()), true);
            }
            true
        });
    for e in it {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                if let Some(p) = err.path() {
                    out.unlisted.push(rel_posix(root, p));
                }
                continue;
            }
        };
        if !e.file_type().is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let rel = rel_posix(root, e.path());
        if super::ignore::is_rule_file(&name)
            || default_ignored(&name)
            || sensitive_name(&name)
            || rules.is_ignored(&rel, false)
            || !supported(e.path())
        {
            continue;
        }
        if let Some(x) = &exts {
            if !x.contains(&ext_of(e.path())) {
                continue;
            }
        }
        let md = match e.metadata() {
            Ok(m) => m,
            Err(_) => {
                out.unlisted.push(rel);
                continue;
            }
        };
        if md.len() > MAX_FILE_BYTES {
            continue;
        }
        if pats.iter().any(|g| g.is_match(&rel)) {
            out.pattern_ignored.insert(rel);
            continue;
        }
        out.all.insert(rel);
        found.push((
            md.modified().unwrap_or(std::time::UNIX_EPOCH),
            e.into_path(),
        ));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.truncate(max_files);
    out.files = found.into_iter().map(|f| f.1).collect();
    out
}

/// Walk `root` (newest-first, capped at `max_files`) returning supported files.
pub fn discover(root: &Path, max_files: usize) -> Vec<PathBuf> {
    walk(root, max_files, &WalkOpts::default()).files
}

pub fn html_to_text(html: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    static NL: OnceLock<Regex> = OnceLock::new();
    let block = BLOCK.get_or_init(|| {
        Regex::new(r"(?is)<(script|style|noscript|head)\b.*?</\s*(script|style|noscript|head)\s*>")
            .unwrap()
    });
    let tag = TAG.get_or_init(|| Regex::new(r"(?s)<[^>]*>").unwrap());
    let nl = NL.get_or_init(|| Regex::new(r"\n{3,}").unwrap());
    let s = block.replace_all(html, " ");
    // Keep link targets: `<a href="u">text</a>` -> `text (u)`.
    let link =
        Regex::new(r#"(?is)<a\b[^>]*?\bhref\s*=\s*["']([^"']+)["'][^>]*>(.*?)</a\s*>"#).unwrap();
    let s = link.replace_all(&s, |c: &regex::Captures| {
        let (href, inner) = (c[1].trim(), c[2].to_string());
        let plain = Regex::new(r"(?s)<[^>]*>")
            .unwrap()
            .replace_all(&inner, "")
            .trim()
            .to_string();
        if href.starts_with('#')
            || href.to_ascii_lowercase().starts_with("javascript:")
            || plain.is_empty()
            || plain == href
        {
            inner
        } else {
            format!("{inner} ({href})")
        }
    });
    let s = Regex::new(r"(?i)</?(p|div|br|li|h[1-6]|tr|section|article)\b[^>]*>")
        .unwrap()
        .replace_all(&s, "\n");
    let s = tag.replace_all(&s, " ");
    let s = s
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let lines: Vec<String> = s
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    nl.replace_all(&lines.join("\n"), "\n\n").trim().to_string()
}

/// Exact-host allow-list check (`example.com` does not cover `docs.example.com`).
pub fn host_allowed(url: &str, hosts: &[String]) -> Result<()> {
    let u = reqwest::Url::parse(url).map_err(|e| anyhow!("bad url: {e}"))?;
    if u.scheme() != "https" && u.scheme() != "http" {
        bail!("only http(s) links can be added");
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if let Err(e) = crate::governance::effective().check_host(&host) {
        bail!("egress policy: {e}");
    }
    if !hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        bail!("host `{host}` is not in knowledge.doc_ingest_hosts (nothing is fetched until a host is listed)");
    }
    Ok(())
}

/// Fetch one page (no redirects off-list: redirects are followed manually, each hop re-checked).
pub async fn fetch_url(url: &str, hosts: &[String]) -> Result<String> {
    host_allowed(url, hosts)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let mut cur = url.to_string();
    for _ in 0..5 {
        let resp = client
            .get(&cur)
            .send()
            .await
            .map_err(|e| anyhow!("fetch failed: {e}"))?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("redirect without location"))?;
            let next = reqwest::Url::parse(&cur)?.join(loc)?;
            host_allowed(next.as_str(), hosts)?;
            cur = next.to_string();
            continue;
        }
        if !resp.status().is_success() {
            bail!("fetch failed: HTTP {}", resp.status());
        }
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = resp.bytes().await?;
        if bytes.len() > MAX_PAGE_BYTES {
            bail!("page too large");
        }
        let body = String::from_utf8_lossy(&bytes).to_string();
        return Ok(
            if ct.contains("html") || body.trim_start().starts_with('<') {
                html_to_text(&body)
            } else {
                body
            },
        );
    }
    bail!("too many redirects")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_text() {
        let h = "<html><head><title>x</title><style>a{}</style></head><body><h1>Hi &amp; bye</h1><script>var a=1;</script><p>one</p><p>two  words</p></body></html>";
        let t = html_to_text(h);
        assert!(
            t.contains("Hi & bye") && t.contains("one") && t.contains("two words"),
            "{t}"
        );
        assert!(!t.contains("var a") && !t.contains("a{}"));
    }

    #[test]
    fn host_match_is_exact() {
        let hs = vec!["example.com".to_string()];
        assert!(host_allowed("https://example.com/x", &hs).is_ok());
        assert!(host_allowed("https://docs.example.com/x", &hs).is_err());
        assert!(host_allowed("ftp://example.com/x", &hs).is_err());
        assert!(host_allowed("https://example.com/x", &[]).is_err());
    }

    #[test]
    fn discover_skips_and_filters() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(r.join(".git")).unwrap();
        std::fs::write(r.join("src/a.rs"), "fn a(){}").unwrap();
        std::fs::write(r.join("README.md"), "# hi").unwrap();
        std::fs::write(r.join("img.png"), [0u8; 4]).unwrap();
        std::fs::write(r.join("node_modules/x/b.js"), "x").unwrap();
        std::fs::write(r.join(".git/c.md"), "x").unwrap();
        let mut f: Vec<String> = discover(r, 100)
            .iter()
            .map(|p| p.strip_prefix(r).unwrap().to_string_lossy().into())
            .collect();
        f.sort();
        assert_eq!(f, vec!["README.md", "src/a.rs"]);
        assert_eq!(discover(r, 1).len(), 1);
    }

    #[tokio::test]
    async fn fetch_respects_allowlist_and_redirects() {
        let url = crate::knowledge::embed::tests::mock_server(|path, _| {
            if path == "/page" {
                (200, "<html><body><p>hello page</p></body></html>".into())
            } else {
                (404, "no".into())
            }
        })
        .await;
        assert!(fetch_url(&format!("{url}/page"), &[]).await.is_err());
        let t = fetch_url(&format!("{url}/page"), &["127.0.0.1".into()])
            .await
            .unwrap();
        assert!(t.contains("hello page"));
        assert!(fetch_url(&format!("{url}/missing"), &["127.0.0.1".into()])
            .await
            .is_err());
    }
}
