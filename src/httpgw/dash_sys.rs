//! System routes of the app API: models, skills, MCP servers, doctor, logs, audit and the config
//! registry. See `dash_app.rs` for the route summary and `docs/DASHBOARD_API.md` for shapes.
use super::auth::Claims;
use super::dash_app::{
    bad, body_obj, clip, coded, home, internal, is_master, not_found, q_usize, str_of, text_of,
};
use super::http::{Request, Response};
use super::Gateway;
use crate::config_layers as cl;
use crate::config_registry as reg;
use crate::mcp_admin::{self, Place};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) async fn dispatch(
    gw: &Arc<Gateway>,
    req: &Request,
    m: &str,
    pattern: &str,
    caps: &[String],
    claims: &Option<Claims>,
) -> Option<Response> {
    let id = caps.first().cloned().unwrap_or_default();
    Some(match (m, pattern) {
        ("GET", "/api/models") => models(gw),
        ("GET", "/api/skills") => skills_list(gw),
        ("GET", "/api/skills/{name}") => skill_show(gw, &id),
        ("PUT", "/api/skills/{name}") => skill_put(gw, req, &id),
        ("GET", "/api/mcp/servers") => mcp_list(gw),
        ("POST", "/api/mcp/servers") => mcp_add(gw, req, claims),
        ("DELETE", "/api/mcp/servers/{name}") => mcp_remove(gw, &id),
        ("POST", "/api/mcp/servers/{name}/probe") => mcp_probe(gw, &id).await,
        ("POST", "/api/mcp/servers/{name}/enabled") => mcp_enabled(gw, req, &id),
        ("GET", "/api/doctor") => doctor(gw, req).await,
        ("GET", "/api/logs") => logs(gw, req),
        ("GET", "/api/audit") => audit(gw, req),
        ("GET", "/api/config/registry") => config_registry(gw),
        ("PUT", "/api/config") => config_put(gw, req, claims),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// models

fn region(gw: &Gateway) -> String {
    gw.engine
        .config()
        .region
        .clone()
        .or_else(|| std::env::var("AWS_REGION").ok())
        .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
        .unwrap_or_else(|| "us-east-1".into())
}

fn models(gw: &Gateway) -> Response {
    let mut r = crate::models::Registry::default();
    r.merge_overlay(&home(gw).join("models.json"));
    let region = region(gw);
    let rows: Vec<Value> = r
        .rows()
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
            v["resolved_id"] = json!(r.resolve(&m.key, &region).id);
            v
        })
        .collect();
    Response::json(
        200,
        &json!({
            "default": r.default_model().key,
            "configured": gw.engine.config().model,
            "backend": gw.engine.config().backend,
            "region": region,
            "models": rows,
        }),
    )
}

// ---------------------------------------------------------------------------------------------
// skills

struct SkillRow {
    name: String,
    description: String,
    source: &'static str,
    path: Option<PathBuf>,
    body: Option<&'static str>,
}

fn discover(gw: &Gateway) -> Vec<SkillRow> {
    let h = home(gw);
    let mut out: Vec<SkillRow> = vec![];
    let mut put = |r: SkillRow| {
        out.retain(|x| x.name != r.name);
        out.push(r);
    };
    for (name, body) in crate::builtin_skills::BUILTIN {
        let (_, desc) = crate::agents::parse_frontmatter(body);
        put(SkillRow {
            name: (*name).into(),
            description: desc.unwrap_or_default(),
            source: "builtin",
            path: None,
            body: Some(body),
        });
    }
    for (dir, source) in [
        (h.join("skills").join("auto"), "auto"),
        (h.join("skills"), "user"),
        (gw.cwd.join(".dev-team").join("skills"), "project"),
    ] {
        for s in crate::agents::discover_skills_in(&[dir]) {
            // `skills/auto/<slug>` is also a directory of `skills/`; keep it labelled `auto`.
            let source = if source == "user" && s.path.components().any(|c| c.as_os_str() == "auto")
            {
                "auto"
            } else {
                source
            };
            put(SkillRow {
                name: s.name,
                description: s.description,
                source,
                path: Some(s.path),
                body: None,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn skill_json(r: &SkillRow) -> Value {
    json!({"name": r.name, "description": r.description, "source": r.source,
           "editable": r.source == "user", "path": r.path})
}

fn skills_list(gw: &Gateway) -> Response {
    let rows: Vec<Value> = discover(gw).iter().map(skill_json).collect();
    Response::json(200, &json!({"skills": rows}))
}

fn valid_skill_name(n: &str) -> bool {
    let mut cs = n.chars();
    n.len() <= 64
        && cs
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn skill_show(gw: &Gateway, name: &str) -> Response {
    let Some(r) = discover(gw).into_iter().find(|r| r.name == name) else {
        return not_found("skill");
    };
    let content = match (&r.path, r.body) {
        (Some(p), _) => std::fs::read_to_string(p).unwrap_or_default(),
        (None, Some(b)) => b.to_string(),
        _ => String::new(),
    };
    let mut v = skill_json(&r);
    v["content"] = json!(crate::redact::redact(&clip(&content, 256 * 1024)));
    Response::json(200, &v)
}

fn skill_put(gw: &Gateway, req: &Request, name: &str) -> Response {
    if !valid_skill_name(name) {
        return bad(
            "invalid_name",
            "skill names are lower-case letters, digits, `-` and `_` (max 64)",
        );
    }
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(content) = b.get("content").and_then(Value::as_str) else {
        return bad("missing_content", "`content` (string) is required");
    };
    if content.trim().is_empty() {
        return bad("missing_content", "`content` must not be empty");
    }
    if content.len() > 128 * 1024 {
        return bad("content_too_long", "a skill is limited to 128 KiB");
    }
    let prev = discover(gw).into_iter().find(|r| r.name == name);
    let dir = home(gw).join("skills").join(name);
    let r = std::fs::create_dir_all(&dir)
        .map_err(anyhow::Error::from)
        .and_then(|_| crate::store::atomic_write(&dir.join("SKILL.md"), content.as_bytes()));
    match r {
        Ok(()) => Response::json(
            if prev.is_some() { 200 } else { 201 },
            &json!({"ok": true, "name": name, "created": prev.is_none(),
                    "overrides": prev.filter(|p| p.source != "user").map(|p| p.source)}),
        ),
        Err(e) => internal(e),
    }
}

// ---------------------------------------------------------------------------------------------
// MCP servers

fn mcp_ctx(gw: &Gateway) -> crate::mcp_client::Ctx {
    let h = home(gw);
    crate::mcp_client::Ctx {
        quarantine: crate::store::mcp_quarantine::QuarantineStore::at(
            h.join("mcp-quarantine.json"),
        ),
        approvals: crate::mcp_client::Approvals::at(h.join("mcp-approvals.json")),
    }
}

fn describe(t: &crate::mcp_client::Transport) -> String {
    match t {
        crate::mcp_client::Transport::Stdio { command, args, .. } => {
            std::iter::once(command.as_str())
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        }
        crate::mcp_client::Transport::Http { url, .. } => url.clone(),
    }
}

fn mcp_list(gw: &Gateway) -> Response {
    let ctx = mcp_ctx(gw);
    let cfg = gw.engine.config();
    let loaded = crate::mcp_client::load_specs(cfg, None, &gw.cwd, &ctx.approvals);
    let snap = ctx.quarantine.snapshot();
    let cache = mcp_admin::read_probe_cache(&home(gw));
    let rows: Vec<Value> = loaded
        .specs
        .iter()
        .map(|s| {
            let q = snap.get(&s.name).filter(|r| r.launch == s.launch_hash());
            let pc = cache.get(&s.name);
            json!({
                "name": s.name, "origin": s.origin.label(), "transport": s.kind(),
                "target": crate::redact::redact(&describe(&s.transport)),
                "disabled": s.disabled, "approved": s.approved, "surfaces": s.surfaces,
                "failures": q.map(|r| r.fails).unwrap_or(0),
                "probed_at": pc.and_then(|c| c.get("probedAt")).cloned(),
                "last_status": pc.and_then(|c| c.get("status")).cloned(),
                "tools": pc.and_then(|c| c.get("tools")).cloned(),
                "hint": pc.and_then(|c| c["status"].as_str()).and_then(|st| mcp_admin::status_hint(&s.name, st)),
                "quarantined": ctx.quarantine.is_excluded(&s.name, &s.launch_hash(), cfg.mcp_quarantine_after),
            })
        })
        .collect();
    Response::json(200, &json!({"servers": rows, "warnings": loaded.warnings}))
}

fn pairs(v: Option<&Value>, what: &str) -> Result<Vec<String>, Response> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Object(m)) => Ok(m
            .iter()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
            .collect()),
        Some(_) => Err(bad(
            &format!("invalid_{what}"),
            &format!("`{what}` must be an object of strings"),
        )),
    }
}

fn mcp_add(gw: &Gateway, req: &Request, claims: &Option<Claims>) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = match str_of(&b, "name") {
        Ok(Some(n)) if !n.trim().is_empty() => n.trim().to_string(),
        Ok(_) => return bad("missing_name", "`name` is required"),
        Err(r) => return r,
    };
    let command = match str_of(&b, "command") {
        Ok(c) => c.filter(|c| !c.trim().is_empty()),
        Err(r) => return r,
    };
    let url = match str_of(&b, "url") {
        Ok(u) => u.filter(|u| !u.trim().is_empty()),
        Err(r) => return r,
    };
    // A stdio server is a program the gateway launches without an approval prompt.
    if command.is_some() && !is_master(claims) {
        return coded(
            403,
            "owner_only",
            "command (stdio) servers can only be added with the master API token",
        );
    }
    let args: Vec<String> = match b.get("args") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        Some(_) => return bad("invalid_args", "`args` must be a list of strings"),
    };
    let (env, headers) = match (
        pairs(b.get("env"), "env"),
        pairs(b.get("headers"), "headers"),
    ) {
        (Ok(e), Ok(h)) => (e, h),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let entry = match mcp_admin::build_entry(command, &args, &env, url, &headers) {
        Ok(e) => e,
        Err(e) => return bad("invalid_server", &format!("{e:#}")),
    };
    let force = b.get("force").and_then(Value::as_bool).unwrap_or(false);
    let h = home(gw);
    match mcp_admin::add_servers(
        Place::UserJson,
        vec![(name.clone(), entry)],
        force,
        &h.join("config.toml"),
        &h,
        &gw.cwd,
    ) {
        Ok(names) => Response::json(201, &json!({"ok": true, "added": names})),
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("already exists") {
                coded(409, "exists", &m)
            } else {
                bad("invalid_server", &m)
            }
        }
    }
}

fn mcp_remove(gw: &Gateway, name: &str) -> Response {
    let h = home(gw);
    match mcp_admin::remove_server(name, &h.join("config.toml"), &h, &gw.cwd) {
        Ok(p) => Response::json(
            200,
            &json!({"ok": true, "place": format!("{p:?}"),
                    "note": "a server defined in config.toml stays loaded until the gateway restarts"}),
        ),
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("no MCP server") {
                not_found("MCP server")
            } else {
                internal(e)
            }
        }
    }
}

fn mcp_enabled(gw: &Gateway, req: &Request, name: &str) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(enabled) = b.get("enabled").and_then(Value::as_bool) else {
        return bad("missing_enabled", "`enabled` (boolean) is required");
    };
    let tool = match str_of(&b, "tool") {
        Ok(t) => t.filter(|t| !t.is_empty()),
        Err(r) => return r,
    };
    let h = home(gw);
    match mcp_admin::set_enabled(name, enabled, tool, &h.join("config.toml"), &h, &gw.cwd) {
        Ok(msg) => Response::json(200, &json!({"ok": true, "message": msg})),
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("no MCP server") {
                not_found("MCP server")
            } else {
                bad("invalid_request", &m)
            }
        }
    }
}

async fn mcp_probe(gw: &Gateway, name: &str) -> Response {
    use crate::mcp_client::{exposed_name, verdict_for_error, McpError, McpServer, Transport};
    use crate::store::mcp_quarantine::Verdict;
    let ctx = mcp_ctx(gw);
    let cfg = gw.engine.config();
    let loaded = crate::mcp_client::load_specs(cfg, None, &gw.cwd, &ctx.approvals);
    let Some(mut spec) = loaded.specs.into_iter().find(|s| s.name == name) else {
        return not_found("MCP server");
    };
    if spec.disabled {
        return Response::json(200, &json!({"name": name, "status": "disabled"}));
    }
    if !spec.approved {
        return Response::json(200, &json!({"name": name, "status": "unapproved"}));
    }
    spec.startup_timeout = mcp_admin::probe_timeout(
        cfg.mcp_probe_timeout_secs,
        matches!(spec.transport, Transport::Stdio { .. }),
    );
    let launch = spec.launch_hash();
    let server = McpServer::new(spec.clone(), gw.cwd.clone());
    let row = match server.start().await {
        Ok(tools) => {
            let _ = ctx.quarantine.record(
                &spec.name,
                &launch,
                &Verdict::Ok,
                cfg.mcp_quarantine_after.max(1),
            );
            let names: Vec<String> = tools
                .iter()
                .filter(|t| spec.tool_enabled(&t.name))
                .map(|t| exposed_name(&spec.name, &t.name))
                .collect();
            json!({"name": name, "status": "ok", "tools": names})
        }
        Err(e) => {
            let _ = ctx.quarantine.record(
                &spec.name,
                &launch,
                &verdict_for_error(&e),
                cfg.mcp_quarantine_after,
            );
            let status = match e {
                McpError::Timeout => "timeout",
                McpError::Auth(_) => "needs_auth",
                McpError::Rpc { .. } => "refused",
                McpError::Transport(_) => "error",
            };
            json!({"name": name, "status": status,
                   "error": crate::redact::redact(&e.to_string()),
                   "hint": mcp_admin::status_hint(name, status)})
        }
    };
    mcp_admin::record_probe(
        &home(gw),
        name,
        row["status"].as_str().unwrap_or("error"),
        row["tools"].as_array().map(|t| t.len()),
        "handshake",
    );
    Response::json(200, &row)
}

// ---------------------------------------------------------------------------------------------
// doctor, logs, audit

async fn doctor(gw: &Gateway, req: &Request) -> Response {
    use crate::cli::Level;
    use crate::doctor_extra::Lv;
    let online = req
        .query
        .get("online")
        .is_some_and(|v| v == "1" || v == "true");
    let cfg = gw.engine.config().clone();
    // `doctor_checks` borrows a non-`Sync` env closure across awaits, so it runs on a blocking
    // thread that drives it to completion.
    let handle = tokio::runtime::Handle::current();
    let cfg1 = cfg.clone();
    let checks = tokio::task::spawn_blocking(move || {
        handle.block_on(async {
            let env = |k: &str| std::env::var(k).ok();
            crate::cli::doctor_checks(&cfg1, !online, &env).await
        })
    })
    .await
    .unwrap_or_default();
    let mut rows: Vec<(Lv, String, String, Option<String>)> = checks
        .iter()
        .map(|c| {
            let l = match c.level {
                Level::Ok => Lv::Ok,
                Level::Warn => Lv::Warn,
                Level::Fail => Lv::Fail,
            };
            (l, c.name.clone(), c.detail.clone(), None)
        })
        .collect();
    let (cfg2, cwd) = (cfg.clone(), gw.cwd.clone());
    let extra = tokio::task::spawn_blocking(move || {
        let env = |k: &str| std::env::var(k).ok();
        let mut v: Vec<_> = crate::doctor_extra::collect(&cfg2, &cwd, &env)
            .into_iter()
            .map(|r| (r.level, r.name, r.detail, r.fix))
            .collect();
        v.extend(
            crate::doctor_creds::collect(&env)
                .into_iter()
                .map(|r| (r.level, r.name, r.detail, r.fix)),
        );
        v
    })
    .await
    .unwrap_or_default();
    rows.extend(extra);
    let level = |l: &Lv| match l {
        Lv::Ok => "ok",
        Lv::Warn => "warn",
        Lv::Fail => "fail",
    };
    let count = |s: &str| rows.iter().filter(|r| level(&r.0) == s).count();
    let summary = json!({"ok": count("ok"), "warn": count("warn"), "fail": count("fail")});
    let out: Vec<Value> = rows
        .iter()
        .map(|(l, n, d, f)| json!({"level": level(l), "name": n, "detail": crate::redact::redact(d), "fix": f}))
        .collect();
    Response::json(
        200,
        &json!({"rows": out, "summary": summary, "backend": cfg.backend, "online": online}),
    )
}

/// The last `n` lines of a file (reads at most the final 512 KiB).
fn tail_file(p: &Path, n: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(p) else {
        return vec![];
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(512 * 1024);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0); // partial first line
    }
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn level_rank(line: &str) -> Option<u8> {
    [
        (" TRACE ", 0u8),
        (" DEBUG ", 1),
        (" INFO ", 2),
        (" WARN ", 3),
        (" ERROR ", 4),
    ]
    .iter()
    .find(|(t, _)| line.contains(t))
    .map(|(_, r)| *r)
}

fn logs(gw: &Gateway, req: &Request) -> Response {
    let n = q_usize(req, "lines", 200, 2000);
    let source = req
        .query
        .get("source")
        .map(String::as_str)
        .unwrap_or("gateway");
    let path = match source {
        "gateway" => crate::gwctl::gateway_log_path(&home(gw)),
        "audit" => home(gw).join("audit.jsonl"),
        _ => return bad("invalid_source", "`source` must be gateway or audit"),
    };
    let min = match req
        .query
        .get("level")
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") => None,
        Some("debug") => Some(1u8),
        Some("info") => Some(2),
        Some("warn") => Some(3),
        Some("error") => Some(4),
        Some(_) => {
            return bad(
                "invalid_level",
                "`level` must be debug, info, warn or error",
            )
        }
    };
    let mut lines = tail_file(&path, if min.is_some() { 5000 } else { n });
    if let Some(min) = min {
        lines.retain(|l| level_rank(l).is_none_or(|r| r >= min));
        let skip = lines.len().saturating_sub(n);
        lines.drain(..skip);
    }
    let lines: Vec<String> = lines.iter().map(|l| crate::redact::redact(l)).collect();
    Response::json(
        200,
        &json!({"source": source, "path": path, "exists": path.exists(), "lines": lines}),
    )
}

fn audit(gw: &Gateway, req: &Request) -> Response {
    let Some(sel) = &gw.sel else {
        return Response::json(200, &json!({"enabled": false, "events": []}));
    };
    let limit = q_usize(req, "limit", 100, 1000);
    let when = |k: &str| -> Result<Option<chrono::DateTime<chrono::Utc>>, Response> {
        match req.query.get(k).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => crate::store::sel::parse_when(s)
                .map(Some)
                .map_err(|e| bad(&format!("invalid_{k}"), &format!("{e:#}"))),
        }
    };
    let (since, until) = match (when("since"), when("until")) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let opt = |k: &str| req.query.get(k).filter(|s| !s.is_empty()).cloned();
    let filter = crate::store::sel::Filter {
        since,
        until,
        operation: opt("operation"),
        outcome: opt("outcome"),
        source: opt("source"),
        caller: opt("caller"),
    };
    let scan = match sel.scan(&filter, limit) {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let mut events = scan.events;
    events.reverse(); // newest first
    let mut out = json!({
        "enabled": true, "events": events, "scanned": scan.scanned, "capped": scan.capped,
    });
    if req
        .query
        .get("verify")
        .is_some_and(|v| v == "1" || v == "true")
    {
        out["verify"] = match sel.verify() {
            Ok(v) => json!({
                "integrity": v.integrity(), "entries": v.entries, "segments": v.segments,
                "tampered": v.tampered(), "problems": v.problems,
                "dropped_events": crate::store::sel::DROPPED_EVENTS.load(std::sync::atomic::Ordering::Relaxed),
            }),
            Err(e) => json!({"integrity": "unverifiable", "problems": [format!("{e:#}")]}),
        };
    }
    Response::json(200, &out)
}

// ---------------------------------------------------------------------------------------------
// config registry

/// Keys only the master token may change: they widen what unattended code may do or move trust.
const OWNER_ONLY: &[&str] = &[
    "approval_mode",
    "claude_bin",
    "profile",
    "mcp_servers",
    "gateway",
    "governance",
    "hooks",
    "sel",
    "connections",
    "sandbox",
    "trust",
    "secrets",
];
/// Subtrees the registry view hides (managed by their own routes, or may hold credentials).
const HIDDEN: &[&str] = &["mcp_servers.", "crews.", "connections.", "channel_presets."];

fn enum_of(key: &str) -> Option<Vec<&'static str>> {
    Some(match key {
        "approval_mode" => vec!["ask", "auto", "readonly"],
        "backend" => vec!["bedrock", "claude"],
        "default_memory_mode" => vec!["persistent", "incognito", "temporary"],
        "effort" => vec!["low", "medium", "high", "max", "off"],
        _ => return None,
    })
}

fn merge(into: &mut Value, over: &Value) {
    match (into, over) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (slot, v) => *slot = v.clone(),
    }
}

fn leaves(v: &Value, prefix: &str, out: &mut Vec<(String, Value)>) {
    match v {
        Value::Object(m) if !m.is_empty() => {
            for (k, c) in m {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                leaves(c, &p, out);
            }
        }
        other => out.push((prefix.to_string(), other.clone())),
    }
}

fn secretish(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "api_key",
        "apikey",
        "credential",
    ]
    .iter()
    .any(|s| k.contains(s))
}

fn type_name(key: &str, default: &Value, value: &Value) -> &'static str {
    if let Some(x) = reg::extra(key) {
        return match x.kind {
            reg::Kind::Str => "string",
            reg::Kind::Int => "integer",
            reg::Kind::Float => "float",
            reg::Kind::Bool => "boolean",
            reg::Kind::List => "list",
            reg::Kind::Open => "object",
        };
    }
    for v in [value, default] {
        match v {
            Value::Bool(_) => return "boolean",
            Value::Number(n) => return if n.is_f64() { "float" } else { "integer" },
            Value::Array(_) => return "list",
            Value::String(_) => return "string",
            _ => {}
        }
    }
    "string"
}

fn resolve_cfg(gw: &Gateway) -> anyhow::Result<cl::Resolved> {
    let h = home(gw);
    let user = h.join("config.toml");
    let local = h.join("config.local.toml");
    let project = cl::find_project_config(&gw.cwd, &user);
    cl::resolve_layers(
        &user,
        local.is_file().then_some(local.as_path()),
        project.as_deref(),
        &|k| std::env::var(k).ok(),
        &cl::CliOverrides::default(),
    )
}

fn config_registry(gw: &Gateway) -> Response {
    let r = match resolve_cfg(gw) {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let mut defaults = reg::extras_schema();
    merge(
        &mut defaults,
        &serde_json::to_value(crate::config::Config::default()).unwrap_or(Value::Null),
    );
    let effective = cl::effective_json(&r);
    let (mut dl, mut el) = (vec![], vec![]);
    leaves(&defaults, "", &mut dl);
    leaves(&effective, "", &mut el);
    let defaults_by: std::collections::BTreeMap<String, Value> = dl.into_iter().collect();
    let values_by: std::collections::BTreeMap<String, Value> = el.into_iter().collect();
    let mut keys: Vec<&String> = defaults_by.keys().chain(values_by.keys()).collect();
    keys.sort();
    keys.dedup();
    let rows: Vec<Value> = keys
        .into_iter()
        .filter(|k| !k.is_empty() && !HIDDEN.iter().any(|h| k.starts_with(h)))
        .map(|k| {
            let d = defaults_by.get(k).cloned().unwrap_or(Value::Null);
            let v = values_by.get(k).cloned().unwrap_or(Value::Null);
            let sensitive = secretish(k);
            let mut row = json!({
                "key": k, "type": type_name(k, &d, &v),
                "default": if sensitive { Value::Null } else { d },
                "value": if sensitive && !v.is_null() { json!("********") } else { v },
                "origin": r.origin(k).label(),
                "sensitive": sensitive,
                "owner_only": OWNER_ONLY.iter().any(|o| k == o || k.starts_with(&format!("{o}."))),
            });
            if let Some(b) = reg::bound(k) {
                row["bounds"] =
                    json!({"min": b.min, "max": b.max, "zero_ok": b.zero_ok, "range": b.range()});
            }
            if let Some(e) = enum_of(k) {
                row["enum"] = json!(e);
            }
            row
        })
        .collect();
    Response::json(
        200,
        &json!({
            "keys": rows,
            "warnings": r.warnings,
            "files": {
                "user": r.user_file,
                "local": home(gw).join("config.local.toml"),
                "project": r.project_file,
            },
            "restart_required": true,
        }),
    )
}

fn config_put(gw: &Gateway, req: &Request, claims: &Option<Claims>) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let key = match text_of(&b, "key") {
        Ok(k) => reg::canonical(&k).to_string(),
        Err(r) => return r,
    };
    if OWNER_ONLY
        .iter()
        .any(|o| key == *o || key.starts_with(&format!("{o}.")))
        && !is_master(claims)
    {
        return coded(
            403,
            "owner_only",
            &format!("`{key}` can only be changed with the master API token"),
        );
    }
    let local = b.get("local").and_then(Value::as_bool).unwrap_or(false)
        || b.get("scope").and_then(Value::as_str) == Some("local");
    let file = if local {
        home(gw).join("config.local.toml")
    } else {
        home(gw).join("config.toml")
    };
    let Some(value) = b.get("value") else {
        return bad(
            "missing_value",
            "`value` is required (null removes the key)",
        );
    };
    let (op, res): (&str, anyhow::Result<()>) = match value {
        Value::Null => ("config_unset", cl::unset_key(&file, &key).map(|_| ())),
        v => {
            let raw = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (
                "config_set",
                cl::set_key_report(&file, &key, &raw).map(|_| ()),
            )
        }
    };
    if let Err(e) = res {
        return bad("invalid_value", &format!("{e:#}"));
    }
    if let Some(sel) = &gw.sel {
        use crate::store::sel::{outcome, SecurityEvent};
        let ev = SecurityEvent::new(op, op, outcome::INVOKED)
            .with_source("gateway")
            .with_resources(&key)
            .with_metadata(json!({"key": key, "layer": if local {"local"} else {"user"}}));
        let _ = sel.append(ev);
    }
    let mut out: Map<String, Value> = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("key".into(), json!(key));
    out.insert("layer".into(), json!(if local { "local" } else { "user" }));
    out.insert("restart_required".into(), json!(true));
    if let Ok(r) = resolve_cfg(gw) {
        if let Ok(v) = cl::get_value(&r, &key) {
            out.insert(
                "value".into(),
                if secretish(&key) && !v.is_null() {
                    json!("********")
                } else {
                    v
                },
            );
        }
        out.insert("origin".into(), json!(r.origin(&key).label()));
    }
    Response::json(200, &Value::Object(out))
}
