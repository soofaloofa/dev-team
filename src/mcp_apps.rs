//! MCP Apps (SEP-1865), headless half. A server tool may point at a `ui://` HTML resource
//! (`_meta.ui.resourceUri`). A terminal cannot render it, so after a successful call the client
//! fetches the view, checks its MIME profile, saves it as a file under `<home>/mcp-apps/` and
//! adds one line naming the file to the tool output. Tools whose `_meta.ui.visibility` omits
//! `"model"` are app-only and never shown to the model (an authorization boundary, applied even
//! when apps are switched off). `DEV_TEAM_MCP_APPS=0` (or `KIROCREW_MCP_APPS=0`) stops the client
//! advertising the UI extension and saving views.
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const MIME: &str = "text/html;profile=mcp-app";
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/ui";
const MAX_HTML_BYTES: usize = 5 * 1024 * 1024;
const MAX_AGE_SECS: u64 = 24 * 3600;

pub fn enabled() -> bool {
    for k in ["DEV_TEAM_MCP_APPS", "KIROCREW_MCP_APPS"] {
        if let Ok(v) = std::env::var(k) {
            if matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no" | "disabled"
            ) {
                return false;
            }
        }
    }
    true
}

/// `capabilities.extensions` entry declared at `initialize`.
pub fn client_extension() -> Value {
    json!({ EXTENSION_ID: {"mimeTypes": [MIME]} })
}

/// Whether `audience` ("model" or "app") may reach a tool, from `_meta.ui.visibility`.
/// Omitted means both. A declaration that cannot be read denies both audiences.
pub fn visibility_allows(tool: &Value, audience: &str) -> bool {
    let Some(meta) = tool.get("_meta") else {
        return true;
    };
    if meta.is_null() {
        return true;
    }
    let Some(meta) = meta.as_object() else {
        return false;
    };
    let ui = match meta.get("ui") {
        None | Some(Value::Null) => return true,
        Some(Value::Object(o)) => o,
        Some(_) => return false,
    };
    match ui.get("visibility") {
        None => true,
        Some(Value::String(s)) => s == audience,
        Some(Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(audience)),
        Some(_) => false,
    }
}

fn uri_in(meta: &Value) -> Option<String> {
    let u = meta
        .pointer("/ui/resourceUri")
        .or_else(|| meta.get("ui/resourceUri"))?
        .as_str()?;
    u.starts_with("ui://").then(|| u.to_string())
}

/// `ui://` URI declared on a tool definition.
pub fn declared_uri(tool: &Value) -> Option<String> {
    uri_in(tool.get("_meta")?)
}

/// `ui://` URI a call result names, falling back to the tool's declared one.
pub fn result_uri(result: &Value, declared: Option<&str>) -> Option<String> {
    result.get("_meta").and_then(uri_in).or_else(|| {
        declared
            .filter(|u| u.starts_with("ui://"))
            .map(String::from)
    })
}

/// HTML of a `resources/read` result; requires the MCP App MIME profile.
pub fn parse_ui_contents(read: &Value) -> Result<String, String> {
    let first = read
        .get("contents")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or("resources/read returned no contents")?;
    let mime = first.get("mimeType").and_then(Value::as_str);
    if mime != Some(MIME) {
        return Err(format!("unexpected mimeType {mime:?} (want {MIME:?})"));
    }
    let html = if let Some(t) = first.get("text").and_then(Value::as_str) {
        t.to_string()
    } else if let Some(b) = first.get("blob").and_then(Value::as_str) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b)
            .map_err(|e| format!("invalid base64 blob: {e}"))?;
        String::from_utf8(bytes).map_err(|e| format!("blob is not UTF-8: {e}"))?
    } else {
        return Err("contents[0] has neither text nor blob".into());
    };
    if html.len() > MAX_HTML_BYTES {
        return Err(format!("view is over {MAX_HTML_BYTES} bytes"));
    }
    Ok(html)
}

pub fn dir() -> PathBuf {
    crate::paths::home().join("mcp-apps")
}

fn seg(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if t.is_empty() {
        "x".into()
    } else {
        t
    }
}

/// Save a view and return its path. Also removes spool files older than a day.
pub fn save_view(dir: &Path, server: &str, tool: &str, html: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    sweep(dir);
    let name = format!(
        "{}-{}-{}.html",
        seg(server),
        seg(tool),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let p = dir.join(name);
    crate::store::atomic_write(&p, html.as_bytes())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(p)
}

pub fn sweep(dir: &Path) -> usize {
    let mut n = 0;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "html") {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|d| d.as_secs() > MAX_AGE_SECS);
            if old && std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_table() {
        let t = |v: Value| json!({"name":"x","_meta":{"ui":{"visibility":v}}});
        assert!(visibility_allows(&json!({"name":"x"}), "model"));
        assert!(visibility_allows(&json!({"_meta":null}), "model"));
        assert!(visibility_allows(&t(json!(["model", "app"])), "model"));
        assert!(!visibility_allows(&t(json!(["app"])), "model"));
        assert!(visibility_allows(&t(json!(["app"])), "app"));
        assert!(visibility_allows(&t(json!("model")), "model"));
        assert!(!visibility_allows(&t(json!([])), "model"));
        assert!(!visibility_allows(&t(json!(null)), "model"));
        assert!(!visibility_allows(&t(json!(5)), "app"));
        assert!(!visibility_allows(&json!({"_meta":"junk"}), "model"));
        assert!(!visibility_allows(&json!({"_meta":{"ui":"junk"}}), "model"));
        assert!(visibility_allows(&json!({"_meta":{"ui":{}}}), "model"));
    }

    #[test]
    fn uri_extraction_accepts_only_ui_scheme() {
        let d = json!({"_meta":{"ui":{"resourceUri":"ui://a/b"}}});
        assert_eq!(declared_uri(&d).as_deref(), Some("ui://a/b"));
        let flat = json!({"_meta":{"ui/resourceUri":"ui://flat"}});
        assert_eq!(declared_uri(&flat).as_deref(), Some("ui://flat"));
        assert_eq!(
            declared_uri(&json!({"_meta":{"ui":{"resourceUri":"file:///etc/passwd"}}})),
            None
        );
        assert_eq!(
            declared_uri(&json!({"_meta":{"ui":{"resourceUri":5}}})),
            None
        );
        let res = json!({"_meta":{"ui":{"resourceUri":"ui://r"}}});
        assert_eq!(result_uri(&res, Some("ui://d")).as_deref(), Some("ui://r"));
        assert_eq!(
            result_uri(&json!({}), Some("ui://d")).as_deref(),
            Some("ui://d")
        );
        assert_eq!(result_uri(&json!({}), Some("http://d")), None);
    }

    #[test]
    fn contents_parse_rules() {
        let ok = json!({"contents":[{"mimeType":MIME,"text":"<p>hi</p>"}]});
        assert_eq!(parse_ui_contents(&ok).unwrap(), "<p>hi</p>");
        let blob = json!({"contents":[{"mimeType":MIME,"blob":"PGI+eDwvYj4="}]});
        assert_eq!(parse_ui_contents(&blob).unwrap(), "<b>x</b>");
        assert!(
            parse_ui_contents(&json!({"contents":[{"mimeType":"text/html","text":"x"}]})).is_err()
        );
        assert!(parse_ui_contents(&json!({"contents":[{"mimeType":MIME,"blob":"!!"}]})).is_err());
        assert!(parse_ui_contents(&json!({"contents":[{"mimeType":MIME}]})).is_err());
        assert!(parse_ui_contents(&json!({"contents":[]})).is_err());
    }

    #[test]
    fn saves_with_safe_name_and_sweeps() {
        let t = tempfile::tempdir().unwrap();
        let p = save_view(t.path(), "../evil srv", "t/1", "<p/>").unwrap();
        assert_eq!(p.parent().unwrap(), t.path());
        let n = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            n.starts_with("___evil_srv-t_1-") && n.ends_with(".html"),
            "{n}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "<p/>");
        assert_eq!(sweep(t.path()), 0);
    }
}
