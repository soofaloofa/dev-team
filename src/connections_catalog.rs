//! Vendor catalogue behind `dev-team connections catalog|connect <slug>|test`.
//! The data is the built-in registry (slug, MCP url, recommended scopes, revoke hints, gotchas)
//! embedded at build time; vendors that need an operator-registered OAuth app say so.
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::OnceLock;

#[derive(Debug, Clone, Deserialize)]
pub struct Vendor {
    pub name: String,
    pub slug: String,
    pub tier: u8,
    pub category: String,
    pub mcp_url: String,
    #[serde(default)]
    pub recommended_scopes: Vec<String>,
    #[serde(default)]
    pub revoke_page_url: String,
    #[serde(default)]
    pub revoke_manual_path: String,
    #[serde(default)]
    pub docs_url: String,
    #[serde(default)]
    pub gotcha_copy: String,
    #[serde(default)]
    pub prerequisite_copy: String,
    #[serde(default)]
    pub launch_gate_passed: bool,
    /// Needs a pre-registered OAuth client (`--client-id` / `--client-secret`).
    #[serde(default)]
    pub needs_operator_app: bool,
    #[serde(default)]
    pub redirect_host: String,
    #[serde(default)]
    pub redirect_port: u16,
    /// Allowlist-only vendors: not offered.
    #[serde(default)]
    pub hidden: bool,
}

pub fn catalog() -> &'static [Vendor] {
    static C: OnceLock<Vec<Vendor>> = OnceLock::new();
    C.get_or_init(|| {
        serde_json::from_str(include_str!("connections_registry.json")).unwrap_or_default()
    })
}

/// Look a vendor up by slug or display name (case-insensitive). Hidden vendors never match.
pub fn find(key: &str) -> Option<&'static Vendor> {
    let k = key.trim().to_ascii_lowercase();
    catalog()
        .iter()
        .filter(|v| !v.hidden)
        .find(|v| v.slug == k || v.name.to_ascii_lowercase() == k)
}

pub fn render_catalog(all: bool, json_out: bool) -> String {
    let rows: Vec<&Vendor> = catalog().iter().filter(|v| all || !v.hidden).collect();
    if json_out {
        let v: Vec<Value> = rows
            .iter()
            .map(|v| {
                json!({"slug": v.slug, "name": v.name, "category": v.category, "tier": v.tier,
                       "mcp_url": v.mcp_url, "scopes": v.recommended_scopes,
                       "needs_operator_app": v.needs_operator_app,
                       "launch_gate_passed": v.launch_gate_passed, "hidden": v.hidden})
            })
            .collect();
        return serde_json::to_string_pretty(&v).unwrap_or_default();
    }
    let mut o = String::new();
    for v in rows {
        let note = if v.needs_operator_app {
            "needs your own OAuth app"
        } else if v.hidden {
            "allowlist only"
        } else {
            "sign in directly"
        };
        o += &format!(
            "{:<16} {:<22} {}  ({note})\n",
            v.slug, v.category, v.mcp_url
        );
    }
    o.push_str("connect with: dev-team connections connect <slug>\n");
    o
}

/// What `connect <name>` resolves to: the server url, default scope and text to show first.
#[derive(Debug)]
pub struct ConnectPlan {
    pub url: String,
    pub scope: Option<String>,
    pub preamble: Vec<String>,
    pub vendor: Option<&'static Vendor>,
}

/// Resolve `name` against explicit flags, config, then the catalogue.
pub fn plan_connect(
    name: &str,
    url_flag: Option<&str>,
    scope_flag: Option<&str>,
    has_client_id: bool,
    configured_url: Option<String>,
) -> Result<ConnectPlan> {
    let vendor = find(name);
    let mut pre = vec![];
    let url = match (url_flag, configured_url, vendor) {
        (Some(u), _, _) => u.to_string(),
        (None, Some(u), _) => u,
        (None, None, Some(v)) => v.mcp_url.clone(),
        (None, None, None) => bail!(
            "no HTTP MCP server `{name}` in config and no catalogue entry; pass --url (see `dev-team connections catalog`)"
        ),
    };
    if let Some(v) = vendor {
        if !v.gotcha_copy.is_empty() {
            pre.push(v.gotcha_copy.clone());
        }
        if v.needs_operator_app && !has_client_id {
            let mut m = format!(
                "{} needs an OAuth app you register yourself; it has no dynamic client registration.\n",
                v.name
            );
            if !v.prerequisite_copy.is_empty() {
                m += &format!("{}\n", v.prerequisite_copy);
            }
            m += &format!(
                "Register an app with redirect URI http://{}:{}/callback, then save it once:\n  dev-team connections client set {} --client-id <ID> --secret-stdin\n(or pass --client-id/--client-secret to `connect`, or set DEV_TEAM_CONNECTIONS_{}_CLIENT_ID and _CLIENT_SECRET).",
                if v.redirect_host.is_empty() { "127.0.0.1" } else { &v.redirect_host },
                v.redirect_port,
                v.slug,
                crate::connections::slug_upper(&v.slug)
            );
            bail!("{m}");
        }
    }
    let scope = scope_flag.map(str::to_string).or_else(|| {
        vendor
            .filter(|v| !v.recommended_scopes.is_empty())
            .map(|v| v.recommended_scopes.join(" "))
    });
    Ok(ConnectPlan {
        url,
        scope,
        preamble: pre,
        vendor,
    })
}

/// Lines to print after `disconnect`, pointing at where the vendor lists the grant.
pub fn revoke_hint(name: &str) -> Vec<String> {
    let Some(v) = find(name) else { return vec![] };
    let mut l = vec![];
    if !v.revoke_page_url.is_empty() {
        l.push(format!(
            "The grant may still exist at {}; revoke it there.",
            v.revoke_page_url
        ));
    }
    if !v.revoke_manual_path.is_empty() {
        l.push(format!("Where to look: {}", v.revoke_manual_path));
    }
    l
}

/// Server entry to add to config after a successful sign-in.
pub fn config_entry(url: &str) -> Value {
    json!({"url": url})
}

/// `connections test`: initialize + tools/list with the stored token. Never calls a tool.
pub async fn test_connection(
    name: &str,
    cfg: &crate::config::Config,
    cwd: &std::path::Path,
) -> Result<Vec<String>> {
    let ctx = crate::mcp_client::Ctx::default_location();
    let loaded = crate::mcp_client::load_specs(cfg, None, cwd, &ctx.approvals);
    let mut spec = loaded
        .specs
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| {
            anyhow!("no MCP server `{name}` configured (try `dev-team connections connect {name}`)")
        })?;
    if !matches!(spec.transport, crate::mcp_client::Transport::Http { .. }) {
        bail!("`{name}` is a stdio server; connections only apply to HTTP servers");
    }
    spec.startup_timeout = std::time::Duration::from_secs(cfg.mcp_probe_timeout_secs.clamp(5, 120));
    let server = crate::mcp_client::McpServer::new(spec, cwd.to_path_buf());
    match server.start().await {
        Ok(tools) => Ok(tools.into_iter().map(|t| t.name).collect()),
        Err(crate::mcp_client::McpError::Auth(_)) => Err(anyhow!(
            "needs sign-in (dev-team connections connect {name})"
        )),
        Err(e) => Err(anyhow!("{e}")),
    }
}

/// Health text for `connections list`, from the last probe and the quarantine record.
pub fn health_of(
    name: &str,
    probe: &serde_json::Map<String, Value>,
    quarantined: bool,
) -> &'static str {
    if quarantined {
        return "quarantined";
    }
    match probe.get(name).and_then(|p| p["status"].as_str()) {
        Some("ok") => "answering",
        Some("needs_auth") => "needs sign-in",
        Some(_) => "failing",
        None => "not probed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_loads_and_hides_allowlist_vendors() {
        assert_eq!(catalog().len(), 39);
        assert!(find("notion").is_some());
        assert!(find("Notion").is_some());
        assert!(find("figma").is_none(), "tier-3 vendors are hidden");
        assert!(render_catalog(true, false).contains("figma"));
        assert!(!render_catalog(false, false).contains("figma"));
        let j: Value = serde_json::from_str(&render_catalog(false, true)).unwrap();
        assert_eq!(j.as_array().unwrap().len(), 35);
    }

    #[test]
    fn slug_resolves_url_scopes_and_gotcha() {
        let p = plan_connect("linear", None, None, false, None).unwrap();
        assert!(p.url.starts_with("https://mcp.linear.app"));
        assert_eq!(p.scope.as_deref(), Some("read"));
        let n = plan_connect("notion", None, None, false, None).unwrap();
        assert!(n.preamble[0].contains("180 days"));
        // explicit flags win
        let e = plan_connect("linear", Some("https://x/mcp"), Some("a b"), false, None).unwrap();
        assert_eq!(
            (e.url.as_str(), e.scope.as_deref()),
            ("https://x/mcp", Some("a b"))
        );
        // configured url beats the catalogue
        let c = plan_connect("linear", None, None, false, Some("https://mine/mcp".into())).unwrap();
        assert_eq!(c.url, "https://mine/mcp");
        assert!(plan_connect("nope", None, None, false, None).is_err());
    }

    #[test]
    fn operator_app_vendors_print_setup_flow() {
        let err = plan_connect("github", None, None, false, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--client-id") && err.contains("48101"),
            "{err}"
        );
        assert!(plan_connect("github", None, None, true, None).is_ok());
    }

    #[test]
    fn revoke_hints_and_health() {
        assert!(revoke_hint("notion")
            .iter()
            .any(|l| l.contains("app.notion.com")));
        assert!(revoke_hint("custom").is_empty());
        let mut m = serde_json::Map::new();
        m.insert("a".into(), json!({"status": "ok"}));
        m.insert("b".into(), json!({"status": "needs_auth"}));
        m.insert("c".into(), json!({"status": "timeout"}));
        assert_eq!(health_of("a", &m, false), "answering");
        assert_eq!(health_of("b", &m, false), "needs sign-in");
        assert_eq!(health_of("c", &m, false), "failing");
        assert_eq!(health_of("d", &m, false), "not probed");
        assert_eq!(health_of("a", &m, true), "quarantined");
    }
}
