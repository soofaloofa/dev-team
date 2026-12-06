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
    "md", "markdown", "txt", "rst", "org", "adoc", "json", "jsonl", "yaml", "yml", "toml", "csv",
    "tsv", "log", "html", "htm", "xml", "ini", "cfg", "rs", "py", "js", "jsx", "ts", "tsx", "go",
    "java", "kt", "c", "h", "cc", "cpp", "hpp", "rb", "sh", "bash", "zsh", "sql", "swift", "cs",
    "php", "scala", "tf", "css",
];

pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SUPPORTED.contains(&e.to_ascii_lowercase().as_str()))
}

/// Read a supported file as text (HTML is stripped to its text).
pub fn read_file(path: &Path) -> Result<String> {
    let md = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if md.len() > MAX_FILE_BYTES {
        bail!("{} is too large ({} bytes)", path.display(), md.len());
    }
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("{} is not valid UTF-8 text", path.display()))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    Ok(if ext == "html" || ext == "htm" {
        html_to_text(&text)
    } else {
        text
    })
}

/// Walk `root` (newest-first, capped at `max_files`) returning supported files.
pub fn discover(root: &Path, max_files: usize) -> Vec<PathBuf> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let n = e.file_name().to_string_lossy();
            !(e.file_type().is_dir()
                && (HARD_SKIP_DIRS.contains(&n.as_ref()) || n.starts_with('.') && n != "."))
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && supported(e.path()))
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            (md.len() <= MAX_FILE_BYTES).then(|| {
                (
                    md.modified().unwrap_or(std::time::UNIX_EPOCH),
                    e.into_path(),
                )
            })
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    files.truncate(max_files);
    files.into_iter().map(|f| f.1).collect()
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
