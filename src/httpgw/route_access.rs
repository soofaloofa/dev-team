//! Route-access labels: every HTTP route the gateway registers is recorded here with an action
//! name (`<area>.<verb>`) and a stability tier. The labels are a record (surfaced in the audit
//! log and `GET /api/routes`); they never decide who may call a route.
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Request and response shapes only gain fields.
    Stable,
    /// Nearly settled; small changes possible.
    Preview,
    /// No promise.
    Unstable,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Stable => "stable",
            Tier::Preview => "preview",
            Tier::Unstable => "unstable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteAccess {
    pub action: &'static str,
    pub tier: Tier,
}

/// `(METHOD, canonical path pattern, label)`. HEAD of a GET route takes the GET entry.
pub const ROUTES: &[(&str, &str, RouteAccess)] = &[
    ("GET", "/", ra("dashboard.view", Tier::Unstable)),
    ("GET", "/api/health", ra("health.read", Tier::Stable)),
    ("GET", "/api/routes", ra("routes.read", Tier::Unstable)),
    ("POST", "/api/auth/link", ra("auth.link", Tier::Preview)),
    ("POST", "/api/auth/logout", ra("auth.logout", Tier::Preview)),
    ("GET", "/api/agents", ra("agents.read", Tier::Preview)),
    ("GET", "/api/sessions", ra("sessions.list", Tier::Preview)),
    (
        "POST",
        "/api/sessions",
        ra("sessions.create", Tier::Preview),
    ),
    (
        "GET",
        "/api/sessions/{id}",
        ra("sessions.read", Tier::Preview),
    ),
    (
        "DELETE",
        "/api/sessions/{id}",
        ra("sessions.delete", Tier::Preview),
    ),
    (
        "POST",
        "/api/sessions/{id}/turns",
        ra("sessions.turn", Tier::Preview),
    ),
    (
        "POST",
        "/api/sessions/{id}/cancel",
        ra("sessions.cancel", Tier::Preview),
    ),
    ("GET", "/api/approvals", ra("approvals.list", Tier::Preview)),
    (
        "POST",
        "/api/approvals/{id}",
        ra("approvals.resolve", Tier::Preview),
    ),
    ("GET", "/api/events", ra("events.stream", Tier::Unstable)),
    ("GET", "/api/memory", ra("memory.read", Tier::Unstable)),
    ("GET", "/api/cron", ra("cron.read", Tier::Unstable)),
];

const fn ra(action: &'static str, tier: Tier) -> RouteAccess {
    RouteAccess { action, tier }
}

/// `<area>.<verb>`: lower case, dot-joined.
pub fn valid_action_name(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .next()
                    .map(|c| c.is_ascii_lowercase())
                    .unwrap_or(false)
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

pub fn lookup(method: &str, pattern: &str) -> Option<RouteAccess> {
    let m = if method == "HEAD" { "GET" } else { method };
    ROUTES
        .iter()
        .find(|(rm, rp, _)| *rm == m && *rp == pattern)
        .map(|(_, _, a)| *a)
}

pub fn table_json() -> Value {
    Value::Array(
        ROUTES
            .iter()
            .map(|(m, p, a)| json!({"method": m, "path": p, "action": a.action, "tier": a.tier.as_str()}))
            .collect(),
    )
}

/// Match a concrete path against a `{name}` pattern; returns captured segments in order.
pub fn match_pattern(pattern: &str, path: &str) -> Option<Vec<String>> {
    let ps: Vec<&str> = pattern.trim_matches('/').split('/').collect();
    let xs: Vec<&str> = path.trim_matches('/').split('/').collect();
    if ps.len() != xs.len() {
        return None;
    }
    let mut caps = vec![];
    for (p, x) in ps.iter().zip(xs.iter()) {
        if p.starts_with('{') && p.ends_with('}') {
            if x.is_empty() {
                return None;
            }
            caps.push((*x).to_string());
        } else if p != x {
            return None;
        }
    }
    Some(caps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_well_formed_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for (m, p, a) in ROUTES {
            assert!(valid_action_name(a.action), "bad action {}", a.action);
            assert!(seen.insert((*m, *p)), "duplicate {m} {p}");
        }
        assert!(!valid_action_name("Widgets.Read"));
        assert!(!valid_action_name("read"));
    }

    #[test]
    fn head_inherits_get_label() {
        assert_eq!(lookup("HEAD", "/api/health"), lookup("GET", "/api/health"));
        assert!(lookup("POST", "/api/health").is_none());
    }

    #[test]
    fn pattern_matching() {
        assert_eq!(
            match_pattern("/api/sessions/{id}", "/api/sessions/abc"),
            Some(vec!["abc".into()])
        );
        assert_eq!(match_pattern("/", "/"), Some(vec![]));
        assert!(match_pattern("/api/sessions/{id}", "/api/sessions").is_none());
        assert!(match_pattern("/api/sessions/{id}", "/api/sessions/").is_none());
    }
}
