//! The gateway's public origin: `gateway.url`, `gateway.allowed_origins` (and their env
//! overrides), the Origin / CSRF check built on them, and the refresh-cookie `Path` derived from
//! the URL's path prefix for a reverse proxy that strips it.
use serde::{Deserialize, Serialize};

/// `[gateway]` config keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GatewayCfg {
    /// Public URL the dashboard is reached at (`https://host/prefix`). Empty = same-origin only.
    pub url: String,
    /// Extra origins allowed to make cookie-authenticated requests.
    pub allowed_origins: Vec<String>,
}

pub const ENV_URL: &str = "DEV_TEAM_GATEWAY_URL";
pub const ENV_ORIGINS: &str = "DEV_TEAM_GATEWAY_ALLOWED_ORIGINS";
const AUTH_PREFIX: &str = "/api/auth";

/// The settings the request path consults, already normalised.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Net {
    /// `scheme://host[:port]` of `gateway.url`.
    pub origin: Option<String>,
    /// Path prefix of `gateway.url` without a trailing slash; empty when none or unusable.
    pub prefix: String,
    pub allowed: Vec<String>,
}

/// `scheme://host[:port]`, lower-cased, no path; None for anything that is not an http(s) URL.
pub fn origin_of(url: &str) -> Option<String> {
    let u = url.trim();
    let (scheme, rest) = u.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.contains(char::is_whitespace) || host.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{}", host.to_ascii_lowercase()))
}

/// The path prefix a reverse proxy strips: `https://h/dev/team/` -> `/dev/team`. Invalid URLs, a
/// root path and a path that already sits under `/api/auth` all mean "no prefix".
pub fn prefix_of(url: &str) -> String {
    let Some(origin) = origin_of(url) else {
        return String::new();
    };
    let u = url.trim();
    let after = &u[u.find("://").map(|i| i + 3).unwrap_or(0)..];
    let path = after
        .find('/')
        .map(|i| &after[i..])
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let _ = origin;
    let p = path.trim_end_matches('/');
    let ok = !p.is_empty()
        && p.starts_with('/')
        && !p.split('/').any(|s| s == ".." || s == ".")
        && !p.contains("//")
        && !p.contains(|c: char| c.is_whitespace() || c == ';' || c == ',' || c.is_control())
        && p != AUTH_PREFIX
        && !p.starts_with(&format!("{AUTH_PREFIX}/"));
    if ok {
        p.to_string()
    } else {
        String::new()
    }
}

impl Net {
    pub fn from_cfg(c: &GatewayCfg) -> Self {
        let url = std::env::var(ENV_URL)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| c.url.clone());
        let mut allowed: Vec<String> = c
            .allowed_origins
            .iter()
            .filter_map(|o| origin_of(o))
            .collect();
        if let Ok(v) = std::env::var(ENV_ORIGINS) {
            allowed.extend(v.split(',').filter_map(origin_of));
        }
        allowed.sort();
        allowed.dedup();
        Self {
            origin: origin_of(&url),
            prefix: prefix_of(&url),
            allowed,
        }
    }

    /// Whether an `Origin` header is acceptable for a request addressed to `host`: the same host,
    /// the configured public origin, or one of the extra allowed origins.
    pub fn origin_ok(&self, origin: &str, host: &str) -> bool {
        let o = origin.trim();
        let o_host = o.split("://").nth(1).unwrap_or(o);
        if o_host == host {
            return true;
        }
        let Some(norm) = origin_of(o) else {
            return false;
        };
        self.origin.as_deref() == Some(norm.as_str()) || self.allowed.contains(&norm)
    }

    /// `Path` of the refresh cookie: `<prefix>/api/auth`.
    pub fn refresh_path(&self) -> String {
        format!("{}{AUTH_PREFIX}", self.prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_and_prefix_parsing() {
        assert_eq!(
            origin_of("https://Dash.Example.com/x/y"),
            Some("https://dash.example.com".into())
        );
        assert_eq!(origin_of("http://h:8080"), Some("http://h:8080".into()));
        for bad in [
            "",
            "ftp://h",
            "h/path",
            "https://",
            "https://u@h",
            "javascript:alert(1)",
        ] {
            assert_eq!(origin_of(bad), None, "{bad}");
        }
        assert_eq!(prefix_of("https://h/team/"), "/team");
        assert_eq!(prefix_of("https://h/a/b?x=1"), "/a/b");
        // Root, bare host, invalid, and auth-prefixed paths all fall back to none.
        for none in [
            "https://h",
            "https://h/",
            "not a url",
            "https://h/api/auth",
            "https://h/api/auth/x",
            "https://h/a/../b",
            "https://h/a//b",
            "https://h/a;b",
        ] {
            assert_eq!(prefix_of(none), "", "{none}");
        }
        assert_eq!(prefix_of("https://h/api/authx"), "/api/authx");
    }

    #[test]
    fn origin_check_and_refresh_path() {
        let n = Net::from_cfg(&GatewayCfg {
            url: "https://dash.example.com/crew".into(),
            allowed_origins: vec![
                "https://other.example.com/ignored/path".into(),
                "junk".into(),
            ],
        });
        assert_eq!(n.refresh_path(), "/crew/api/auth");
        assert!(n.origin_ok("http://127.0.0.1:1", "127.0.0.1:1"));
        assert!(n.origin_ok("https://dash.example.com", "127.0.0.1:1"));
        assert!(n.origin_ok("HTTPS://DASH.example.com", "127.0.0.1:1"));
        assert!(n.origin_ok("https://other.example.com", "127.0.0.1:1"));
        assert!(!n.origin_ok("https://evil.example.com", "127.0.0.1:1"));
        assert!(!n.origin_ok("null", "127.0.0.1:1"));
        let d = Net::default();
        assert_eq!(d.refresh_path(), "/api/auth");
        assert!(!d.origin_ok("https://dash.example.com", "127.0.0.1:1"));
    }
}
