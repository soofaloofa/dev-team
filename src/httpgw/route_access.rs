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
    ("GET", "/ui/{file}", ra("dashboard.asset", Tier::Unstable)),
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
    (
        "GET",
        "/api/memory/preferences",
        ra("memory.preferences.read", Tier::Unstable),
    ),
    (
        "PUT",
        "/api/memory/preferences",
        ra("memory.preferences.write", Tier::Unstable),
    ),
    (
        "GET",
        "/api/memory/projects",
        ra("memory.projects.read", Tier::Unstable),
    ),
    (
        "PUT",
        "/api/memory/projects",
        ra("memory.projects.write", Tier::Unstable),
    ),
    (
        "GET",
        "/api/memory/history",
        ra("memory.history.read", Tier::Unstable),
    ),
    (
        "PUT",
        "/api/memory/history",
        ra("memory.history.write", Tier::Unstable),
    ),
    (
        "GET",
        "/api/memory/settings",
        ra("memory.settings.read", Tier::Unstable),
    ),
    (
        "PUT",
        "/api/memory/settings",
        ra("memory.settings.write", Tier::Unstable),
    ),
    (
        "GET",
        "/api/cron-folders",
        ra("cron_folders.list", Tier::Unstable),
    ),
    (
        "POST",
        "/api/cron-folders",
        ra("cron_folders.create", Tier::Unstable),
    ),
    (
        "PATCH",
        "/api/cron-folders/{id}",
        ra("cron_folders.rename", Tier::Unstable),
    ),
    (
        "DELETE",
        "/api/cron-folders/{id}",
        ra("cron_folders.delete", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crons/{id}/ack",
        ra("crons.ack", Tier::Unstable),
    ),
    (
        "GET",
        "/api/portability/export",
        ra("portability.export", Tier::Unstable),
    ),
    (
        "POST",
        "/api/portability/preview",
        ra("portability.preview", Tier::Unstable),
    ),
    (
        "POST",
        "/api/portability/import",
        ra("portability.import", Tier::Unstable),
    ),
    (
        "POST",
        "/api/send-message",
        ra("messaging.send", Tier::Unstable),
    ),
    ("GET", "/api/system", ra("system.read", Tier::Unstable)),
    ("GET", "/api/cron", ra("cron.read", Tier::Unstable)),
    ("GET", "/api/runs", ra("runs.list", Tier::Unstable)),
    (
        "POST",
        "/api/runs/{id}/cancel",
        ra("runs.cancel", Tier::Unstable),
    ),
    (
        "POST",
        "/api/runs/{id}/release",
        ra("runs.release", Tier::Unstable),
    ),
    ("GET", "/api/crons", ra("crons.list", Tier::Unstable)),
    ("POST", "/api/crons", ra("crons.create", Tier::Unstable)),
    ("GET", "/api/crons/{id}", ra("crons.read", Tier::Unstable)),
    (
        "PATCH",
        "/api/crons/{id}",
        ra("crons.update", Tier::Unstable),
    ),
    (
        "DELETE",
        "/api/crons/{id}",
        ra("crons.delete", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crons/{id}/enable",
        ra("crons.enable", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crons/{id}/run",
        ra("crons.run", Tier::Unstable),
    ),
    (
        "GET",
        "/api/crons/{id}/history",
        ra("crons.history", Tier::Unstable),
    ),
    ("GET", "/api/lessons", ra("lessons.list", Tier::Unstable)),
    ("POST", "/api/lessons", ra("lessons.create", Tier::Unstable)),
    (
        "DELETE",
        "/api/lessons/{id}",
        ra("lessons.delete", Tier::Unstable),
    ),
    (
        "GET",
        "/api/knowledge/sources",
        ra("knowledge.sources", Tier::Unstable),
    ),
    (
        "GET",
        "/api/knowledge/items",
        ra("knowledge.items", Tier::Unstable),
    ),
    (
        "GET",
        "/api/knowledge/search",
        ra("knowledge.search", Tier::Unstable),
    ),
    (
        "GET",
        "/api/heartbeat/tasks",
        ra("heartbeat.list", Tier::Unstable),
    ),
    (
        "POST",
        "/api/heartbeat/tasks",
        ra("heartbeat.add", Tier::Unstable),
    ),
    (
        "GET",
        "/api/file-search",
        ra("files.search", Tier::Unstable),
    ),
    (
        "GET",
        "/api/path-complete",
        ra("files.complete", Tier::Unstable),
    ),
    ("GET", "/api/file-grep", ra("files.grep", Tier::Unstable)),
    (
        "GET",
        "/api/sessions/search",
        ra("sessions.search", Tier::Unstable),
    ),
    (
        "GET",
        "/api/sessions/{id}/messages",
        ra("sessions.messages", Tier::Unstable),
    ),
    (
        "POST",
        "/api/sessions/{id}/steer",
        ra("sessions.steer", Tier::Unstable),
    ),
    (
        "POST",
        "/api/sessions/{id}/queue",
        ra("sessions.queue", Tier::Unstable),
    ),
    (
        "GET",
        "/api/sessions/{id}/side",
        ra("sessions.side_state", Tier::Unstable),
    ),
    (
        "POST",
        "/api/sessions/{id}/side",
        ra("sessions.side", Tier::Unstable),
    ),
    (
        "POST",
        "/api/sessions/{id}/side/stop",
        ra("sessions.side_stop", Tier::Unstable),
    ),
    (
        "POST",
        "/api/sessions/{id}/side/close",
        ra("sessions.side_close", Tier::Unstable),
    ),
    ("POST", "/api/runs", ra("runs.spawn", Tier::Unstable)),
    ("GET", "/api/runs/{id}", ra("runs.read", Tier::Unstable)),
    (
        "POST",
        "/api/runs/{id}/steer",
        ra("runs.steer", Tier::Unstable),
    ),
    ("GET", "/api/notify", ra("notify.list", Tier::Unstable)),
    ("POST", "/api/notify/ack", ra("notify.ack", Tier::Unstable)),
    (
        "POST",
        "/api/notify/dismiss",
        ra("notify.dismiss", Tier::Unstable),
    ),
    ("GET", "/api/usage", ra("usage.read", Tier::Unstable)),
    ("GET", "/api/status", ra("status.read", Tier::Unstable)),
    ("GET", "/api/summary", ra("summary.read", Tier::Unstable)),
    ("GET", "/api/config", ra("config.read", Tier::Unstable)),
    ("GET", "/api/live", ra("health.live", Tier::Stable)),
    ("GET", "/api/ready", ra("health.ready", Tier::Stable)),
    ("GET", "/api/auth/me", ra("auth.me", Tier::Preview)),
    (
        "POST",
        "/api/auth/refresh",
        ra("auth.refresh", Tier::Preview),
    ),
    (
        "POST",
        "/api/auth/mobile-link",
        ra("auth.mobile_link", Tier::Preview),
    ),
    (
        "GET",
        "/api/sessions/{id}/stats",
        ra("sessions.stats", Tier::Unstable),
    ),
    ("GET", "/api/crews", ra("crews.list", Tier::Unstable)),
    (
        "POST",
        "/api/crews/{name}/rules",
        ra("crews.rule_add", Tier::Unstable),
    ),
    (
        "DELETE",
        "/api/crews/{name}/rules/{n}",
        ra("crews.rule_rm", Tier::Unstable),
    ),
    (
        "PUT",
        "/api/crews/{name}/briefing",
        ra("crews.briefing", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crews/{name}/memory",
        ra("crews.memory_add", Tier::Unstable),
    ),
    ("POST", "/api/crews", ra("crews.upsert", Tier::Unstable)),
    (
        "POST",
        "/api/crews/conduct",
        ra("crews.conduct", Tier::Unstable),
    ),
    ("GET", "/api/crews/{name}", ra("crews.read", Tier::Unstable)),
    (
        "DELETE",
        "/api/crews/{name}",
        ra("crews.delete", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crews/{name}/pause",
        ra("crews.pause", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crews/{name}/resume",
        ra("crews.resume", Tier::Unstable),
    ),
    (
        "POST",
        "/api/crews/{name}/message",
        ra("crews.message", Tier::Unstable),
    ),
    (
        "GET",
        "/api/crews/{name}/timeline",
        ra("crews.timeline", Tier::Unstable),
    ),
    ("GET", "/api/channels", ra("channels.list", Tier::Unstable)),
    (
        "POST",
        "/api/channels",
        ra("channels.create", Tier::Unstable),
    ),
    (
        "GET",
        "/api/channels/{id}",
        ra("channels.read", Tier::Unstable),
    ),
    (
        "POST",
        "/api/channels/{id}/messages",
        ra("channels.post", Tier::Unstable),
    ),
    (
        "DELETE",
        "/api/channels/{id}",
        ra("channels.close", Tier::Unstable),
    ),
    ("GET", "/api/tasks", ra("tasks.list", Tier::Unstable)),
    ("POST", "/api/tasks", ra("tasks.create", Tier::Unstable)),
    ("GET", "/api/tasks/{id}", ra("tasks.read", Tier::Unstable)),
    (
        "POST",
        "/api/tasks/{id}/cancel",
        ra("tasks.cancel", Tier::Unstable),
    ),
    (
        "POST",
        "/api/tasks/{id}/approval",
        ra("tasks.approve", Tier::Unstable),
    ),
    (
        "GET",
        "/api/workflows",
        ra("workflows.list", Tier::Unstable),
    ),
    (
        "GET",
        "/api/workflows/runs",
        ra("workflows.runs", Tier::Unstable),
    ),
    (
        "GET",
        "/api/workflows/runs/{id}",
        ra("workflows.run_read", Tier::Unstable),
    ),
    (
        "POST",
        "/api/workflows/runs/{id}/cancel",
        ra("workflows.run_cancel", Tier::Unstable),
    ),
    (
        "POST",
        "/api/workflows/{name}/run",
        ra("workflows.run", Tier::Unstable),
    ),
    ("GET", "/api/models", ra("models.list", Tier::Unstable)),
    ("GET", "/api/skills", ra("skills.list", Tier::Unstable)),
    (
        "GET",
        "/api/skills/{name}",
        ra("skills.read", Tier::Unstable),
    ),
    (
        "PUT",
        "/api/skills/{name}",
        ra("skills.write", Tier::Unstable),
    ),
    ("GET", "/api/mcp/servers", ra("mcp.list", Tier::Unstable)),
    ("POST", "/api/mcp/servers", ra("mcp.add", Tier::Unstable)),
    (
        "DELETE",
        "/api/mcp/servers/{name}",
        ra("mcp.remove", Tier::Unstable),
    ),
    (
        "POST",
        "/api/mcp/servers/{name}/probe",
        ra("mcp.probe", Tier::Unstable),
    ),
    (
        "POST",
        "/api/mcp/servers/{name}/enabled",
        ra("mcp.enable", Tier::Unstable),
    ),
    ("GET", "/api/doctor", ra("doctor.read", Tier::Unstable)),
    ("GET", "/api/logs", ra("logs.read", Tier::Unstable)),
    ("GET", "/api/audit", ra("audit.read", Tier::Unstable)),
    (
        "GET",
        "/api/config/registry",
        ra("config.registry", Tier::Unstable),
    ),
    ("PUT", "/api/config", ra("config.write", Tier::Unstable)),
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
