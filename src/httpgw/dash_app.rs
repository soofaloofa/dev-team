//! "App experience" API: the REST/SSE routes behind the dashboard's Crews, Channels, Work and
//! System views. Documented route by route in `docs/DASHBOARD_API.md`; the shapes are summarised
//! here. Every route sits behind the gateway's token check, origin barrier and audit labels (the
//! dispatcher does that before it gets here); handlers only validate input and reuse the same
//! engine / CLI code the equivalent `dev-team <cmd>` uses.
//!
//! Errors are `{"error": {"code", "message"}}` with 400 (bad input), 403 (owner-only), 404
//! (unknown id), 409 (busy / conflict) or 500.
//!
//! Crews (`dash_app`)
//!   GET    /api/crews                       {crews:[{name, display_name, description, triggers, agent,
//!                                            model, backend, approval, workspace, memory_store, paused,
//!                                            thread_session, running, queue_depth, last_activity,
//!                                            session_color, avatar, source, default}], default_agent,
//!                                            conductor, warnings}
//!   GET    /api/crews/{name}                roster row + binding, rules, briefing, memory[], activity[],
//!                                            workers[]. `{name}` may also be a conductor root session id.
//!   POST   /api/crews                       {name, description?, triggers?, agent?, model?, backend?,
//!                                            workspace?, memory_store?, display_name?, session_color?,
//!                                            show_sessions_in_list?} add (201) or update (200)
//!   DELETE /api/crews/{name}                remove from config.toml (memory and thread are kept)
//!   POST   /api/crews/{name}/pause|resume   {ok, paused, cancelled?}
//!   POST   /api/crews/{name}/message        {text, mode?: queue|steer, stream?} -> {session, text, usage}
//!                                            (idle member runs a turn; busy/paused member queues:
//!                                            {session, queued:true, result}). `stream:true` or
//!                                            `Accept: text/event-stream` gives the session-turn SSE.
//!   POST   /api/crews/conduct               {goal} -> 202 {session, conductor}; the conductor runs in the
//!                                            background (follow it with GET /api/crews/{session}/timeline)
//!   GET    /api/crews/{name}/timeline       {root, goal, workers[], events[]} (name = crew or conductor
//!                                            session id)
//! Channels (`dash_app`)
//!   GET    /api/channels                    {channels:[...summary], settings, presets}
//!   POST   /api/channels                    {topic, members:[{id, agent?, role?, task?, orchestrator?,
//!                                            listen?}] | preset, orchestrator?} -> 201 {id}
//!   GET    /api/channels/{id}               {channel (members, messages), busy, since?, limit?}
//!   POST   /api/channels/{id}/messages      {text, reply_to?, sender?} -> 202 {message}
//!   DELETE /api/channels/{id}               close
//! Work (`dash_work`)
//!   GET    /api/tasks                       {tasks:[{id, source: queue|run, title, state, ...}], counts}
//!   GET    /api/tasks/{id}                  queue record + events + result, or a task run with steps
//!   POST   /api/tasks                       {prompt, agent?, cwd?, model?, run_at?, max_attempts?} queue, or
//!                                            {goal, mode:"run", agent?, validate?, title?} multi-step run
//!   POST   /api/tasks/{id}/cancel           cancel a queued task or a task run
//!   POST   /api/tasks/{id}/approval         {step, approve} answer a task-run approval gate
//!   GET    /api/workflows                   {workflows:[{name, source, description, args, phases, steps}]}
//!   POST   /api/workflows/{name}/run        {args?, budget?, timeout?} -> 202 {run_id}
//!   GET    /api/workflows/runs              {runs:[{run_id, name, status, started, finished, error}]}
//!   GET    /api/workflows/runs/{id}         run record + calls + events
//!   POST   /api/workflows/runs/{id}/cancel
//! System (`dash_sys`)
//!   GET    /api/models                      {default, configured, region, models:[registry rows]}
//!   GET    /api/skills                      {skills:[{name, description, source, editable}]}
//!   GET    /api/skills/{name}               {name, description, content, source, editable}
//!   PUT    /api/skills/{name}               {content} create/replace a user skill
//!   GET    /api/mcp/servers                 {servers:[...], warnings}
//!   POST   /api/mcp/servers                 {name, command?, args?, env?, url?, headers?, force?} (command
//!                                            servers: master token only)
//!   DELETE /api/mcp/servers/{name}
//!   POST   /api/mcp/servers/{name}/probe    handshake -> {status, tools[], error?}
//!   POST   /api/mcp/servers/{name}/enabled  {enabled, tool?}
//!   GET    /api/doctor[?online=1]           {rows:[{level, name, detail, fix}], summary:{ok,warn,fail}}
//!   GET    /api/logs?lines=&level=&source=  {source, path, lines[]} (gateway log or `audit`)
//!   GET    /api/audit?limit=&verify=1       {events[], verify?}
//!   GET    /api/config/registry             {keys:[{key, type, default, value, origin, bounds?}], files}
//!   PUT    /api/config                      {key, value, local?|scope?} set (null value unsets)
//!   GET    /api/sessions/{id}/stats         {tokens, cost_usd, context_pct, turns, ...}
use super::auth::Claims;
use super::dash_ext::parse_json_object;
use super::http::{Body, Request, Response};
use super::Gateway;
use crate::channel::{AgentSpec, ChannelSettings, Hub, ListenMode, Post, MESSAGE_CAP};
use crate::crews::{self, CrewDef, CrewPatch, CrewSettings};
use crate::ctl::CancelToken;
use crate::lifecycle::{self, SendMode};
use crate::types::Event;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;

pub(super) const MAX_TEXT: usize = 20_000;

/// Live state this API keeps on the gateway.
#[derive(Default)]
pub struct AppState {
    hub: OnceLock<Hub>,
    /// Cancel tokens of workflow runs this gateway started, by run id.
    pub(super) wf_cancel: Mutex<HashMap<String, CancelToken>>,
}

// ---------------------------------------------------------------------------------------------
// shared helpers

pub(super) fn coded(status: u16, code: &str, msg: &str) -> Response {
    Response::json(
        status,
        &json!({"error": {"code": code, "message": msg}, "code": code}),
    )
}
pub(super) fn bad(code: &str, msg: &str) -> Response {
    coded(400, code, msg)
}
pub(super) fn not_found(what: &str) -> Response {
    coded(404, "not_found", &format!("no such {what}"))
}
pub(super) fn internal(e: anyhow::Error) -> Response {
    coded(500, "internal", &format!("{e:#}"))
}
pub(super) fn is_master(claims: &Option<Claims>) -> bool {
    matches!(claims, Some(Claims::Master))
}
pub(super) fn home(gw: &Gateway) -> PathBuf {
    gw.dash.ext.home()
}
fn state_dir(gw: &Gateway) -> PathBuf {
    crews::state_dir(gw.engine.sessions().root())
}
pub(super) fn body_obj(req: &Request) -> Result<Map<String, Value>, Response> {
    parse_json_object(req)
}
pub(super) fn str_of<'a>(b: &'a Map<String, Value>, k: &str) -> Result<Option<&'a str>, Response> {
    match b.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(bad(
            &format!("invalid_{k}"),
            &format!("`{k}` must be a string"),
        )),
    }
}
pub(super) fn text_of(b: &Map<String, Value>, k: &str) -> Result<String, Response> {
    let t = str_of(b, k)?.map(str::trim).unwrap_or("");
    if t.is_empty() {
        return Err(bad(&format!("missing_{k}"), &format!("`{k}` is required")));
    }
    if t.chars().count() > MAX_TEXT {
        return Err(bad(
            &format!("{k}_too_long"),
            &format!("`{k}` is over {MAX_TEXT} characters"),
        ));
    }
    Ok(t.to_string())
}
pub(super) fn q_usize(req: &Request, name: &str, default: usize, max: usize) -> usize {
    req.query
        .get(name)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, max))
        .unwrap_or(default)
}
pub(super) fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}
fn valid_ident(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A turn in the background, tracked like an HTTP turn (`running`, cancellable through
/// `POST /api/sessions/{id}/cancel`). 409 when the session already has a turn.
pub(super) fn start_turn(gw: &Arc<Gateway>, sid: &str, text: &str) -> Result<(), Response> {
    let cancel = CancelToken::new();
    {
        let mut t = gw.turns.lock().unwrap();
        if t.contains_key(sid) {
            return Err(coded(
                409,
                "busy",
                "a turn is already running in this session",
            ));
        }
        t.insert(sid.to_string(), cancel.clone());
    }
    crate::gwctl::note_message();
    let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
    let (g2, sid, text) = (gw.clone(), sid.to_string(), text.to_string());
    tokio::spawn(async move {
        let drain = tokio::spawn(async move { while erx.recv().await.is_some() {} });
        let r = crate::governance::with_surface(
            "http",
            g2.engine.run_turn_cancellable(&sid, &text, etx, cancel),
        )
        .await;
        g2.turns.lock().unwrap().remove(&sid);
        if let Err(e) = &r {
            tracing::warn!("background turn for session {sid} failed: {e:#}");
        }
        g2.broker
            .publish(json!({"type": "turn_done", "session": sid, "ok": r.is_ok()}));
        drain.abort();
    });
    Ok(())
}

fn running(gw: &Gateway, sid: &str) -> bool {
    gw.turns.lock().unwrap().contains_key(sid) || lifecycle::global().status(sid).running
}

/// Session-list extras: crew, model, running, cost and context for one session.
pub(super) fn session_extras(gw: &Gateway, meta: &crate::store::sessions::SessionMeta) -> Value {
    let root = gw.engine.sessions().root();
    let binding = crews::session_binding(root, &meta.id);
    let crew = binding.as_ref().and_then(|b| b.crew.clone());
    let model = binding
        .as_ref()
        .and_then(|b| b.model.clone())
        .or_else(|| meta.model_pin.clone().filter(|m| m != "auto"))
        .or_else(|| gw.engine.config().model.clone());
    let st = usage_of(gw, &meta.id);
    json!({
        "crew": crew,
        "model": model,
        "running": running(gw, &meta.id),
        "cost_usd": st["cost_usd"],
        "turns": st["turns"],
        "context_pct": st["context_pct"],
    })
}

fn usage_of(gw: &Gateway, sid: &str) -> Value {
    use crate::usage::{Totals, UsageStore};
    let store = UsageStore::beside_sessions(gw.engine.sessions().root());
    let recs = store.load_session(sid).unwrap_or_default();
    let mut t = Totals::default();
    for r in &recs {
        t.add(r);
    }
    let last = recs.last();
    json!({
        "recorded": !recs.is_empty(),
        "turns": t.turns,
        "input_tokens": t.input_tokens,
        "output_tokens": t.output_tokens,
        "cache_read_tokens": t.cache_read_tokens,
        "cache_write_tokens": t.cache_write_tokens,
        "cost_usd": t.cost_usd,
        "unpriced_turns": t.unpriced_turns,
        "duration_ms": t.duration_ms,
        "context_pct": last.and_then(|r| r.stats.context_pct),
        "last_model": last.and_then(|r| r.stats.model.clone()),
        "last_turn_at": last.map(|r| r.ts.to_rfc3339()),
        "last_turn_ms": last.map(|r| r.stats.duration_ms),
    })
}

/// `GET /api/sessions/{id}/stats`.
fn session_stats(gw: &Gateway, id: &str) -> Response {
    if !valid_ident(id) {
        return bad("invalid_id", "invalid session id");
    }
    let Ok(meta) = gw.engine.sessions().meta(id) else {
        return not_found("session");
    };
    let mut v = usage_of(gw, id);
    let model = v["last_model"]
        .as_str()
        .map(String::from)
        .or_else(|| meta.model_pin.clone().filter(|m| m != "auto"))
        .or_else(|| gw.engine.config().model.clone());
    v["session"] = json!(id);
    v["agent"] = json!(meta.agent);
    v["backend"] = json!(meta.backend);
    v["window"] = json!(model.as_deref().map(crate::usage::context_window));
    v["model"] = json!(model);
    v["running"] = json!(running(gw, id));
    v["messages"] = json!(gw.engine.sessions().load(id).map(|m| m.len()).unwrap_or(0));
    v["crew"] = json!(crews::session_binding(gw.engine.sessions().root(), id).and_then(|b| b.crew));
    Response::json(200, &v)
}

// ---------------------------------------------------------------------------------------------
// dispatcher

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
        ("GET", "/api/sessions/{id}/stats") => session_stats(gw, &id),
        // ---------------------------------------------------------------- crews
        ("GET", "/api/crews") => crew_list(gw),
        ("POST", "/api/crews") => crew_upsert(gw, req),
        ("POST", "/api/crews/conduct") => crew_conduct(gw, req),
        ("GET", "/api/crews/{name}") => crew_show(gw, &id),
        ("DELETE", "/api/crews/{name}") => crew_delete(gw, &id),
        ("POST", "/api/crews/{name}/pause") => crew_pause(gw, &id),
        ("POST", "/api/crews/{name}/resume") => crew_resume(gw, &id),
        ("POST", "/api/crews/{name}/message") => crew_message(gw, req, &id).await,
        ("GET", "/api/crews/{name}/timeline") => crew_timeline(gw, &id),
        ("POST", "/api/crews/{name}/rules") => crew_rule_add(gw, req, &id),
        ("DELETE", "/api/crews/{name}/rules/{n}") => {
            crew_rule_rm(gw, &id, caps.get(1).map(String::as_str).unwrap_or(""))
        }
        ("PUT", "/api/crews/{name}/briefing") => crew_briefing_set(gw, req, &id),
        ("POST", "/api/crews/{name}/memory") => crew_memory_add(gw, req, &id),
        // ---------------------------------------------------------------- channels
        ("GET", "/api/channels") => channel_list(gw),
        ("POST", "/api/channels") => channel_create(gw, req),
        ("GET", "/api/channels/{id}") => channel_show(gw, req, &id),
        ("POST", "/api/channels/{id}/messages") => channel_post(gw, req, &id),
        ("DELETE", "/api/channels/{id}") => channel_close(gw, &id),
        _ => {
            if let Some(r) = super::dash_work::dispatch(gw, req, m, pattern, caps, claims).await {
                return Some(r);
            }
            return super::dash_sys::dispatch(gw, req, m, pattern, caps, claims).await;
        }
    })
}

// ---------------------------------------------------------------------------------------------
// crews

fn settings(gw: &Gateway) -> CrewSettings {
    let user = home(gw).join("config.toml");
    let mut files = vec![user.clone()];
    if let Some(p) = crate::config_layers::find_project_config(&gw.cwd, &user) {
        files.push(p);
    }
    #[cfg(test)]
    if let Some(s) = crews::TEST_SETTINGS.with(|t| t.borrow().clone()) {
        return s;
    }
    CrewSettings::load_files(&files)
}

fn config_path(gw: &Gateway) -> PathBuf {
    home(gw).join("config.toml")
}

fn thread_session_id(state: &Path, name: &str) -> Option<String> {
    let t = std::fs::read_to_string(state.join("crews").join(name).join("thread.json")).ok()?;
    serde_json::from_str::<Value>(&t)
        .ok()?
        .get("session")?
        .as_str()
        .map(String::from)
}

fn crew_row(gw: &Gateway, set: &CrewSettings, name: &str, d: &CrewDef) -> Value {
    let state = state_dir(gw);
    let cfg = gw.engine.config();
    let tmpl = d
        .agent
        .clone()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or_else(|| crate::agents::DEFAULT_AGENT_NAME.into());
    let agent = gw.engine.load_agent(&gw.cwd, &tmpl).ok();
    let thread = thread_session_id(&state, name).filter(|s| gw.engine.sessions().meta(s).is_ok());
    let meta = thread
        .as_deref()
        .and_then(|s| gw.engine.sessions().meta(s).ok());
    let activity = crews::read_activity(&state, name);
    let last_activity = activity
        .last()
        .and_then(|a| a["ts"].as_str().map(String::from))
        .into_iter()
        .chain(meta.as_ref().map(|m| m.updated.to_rfc3339()))
        .max();
    let (is_running, depth) = match &thread {
        Some(t) => (running(gw, t), lifecycle::global().status(t).queue_depth),
        None => (false, 0),
    };
    json!({
        "name": name,
        "display_name": d.display_name,
        "description": d.description,
        "triggers": d.triggers,
        "agent": tmpl,
        "model": d.model.clone().or_else(|| agent.as_ref().and_then(|a| a.model.clone())).or_else(|| cfg.model.clone()),
        "backend": d.backend.clone().or_else(|| agent.as_ref().and_then(|a| a.backend.clone())).unwrap_or_else(|| cfg.backend.clone()),
        "approval": agent.as_ref().and_then(|a| a.approval_mode.clone()).unwrap_or_else(|| cfg.approval_mode.clone()),
        "workspace": d.workspace,
        "memory_store": d.memory_store.clone().unwrap_or_else(|| name.to_string()),
        "paused": crews::members::is_paused(&state, name),
        "thread_session": thread,
        "running": is_running,
        "queue_depth": depth,
        "last_activity": last_activity,
        "session_color": d.session_color,
        "avatar": d.avatar,
        "source": d.source,
        "default": set.default_agent.as_deref() == Some(name),
    })
}

fn crew_list(gw: &Gateway) -> Response {
    let set = settings(gw);
    let rows: Vec<Value> = set
        .crews
        .iter()
        .map(|(k, d)| crew_row(gw, &set, k, d))
        .collect();
    Response::json(
        200,
        &json!({
            "crews": rows,
            "default_agent": set.default_agent,
            "conductor": set.conductor(),
            "warnings": set.warnings,
        }),
    )
}

fn worker_rows(gw: &Gateway, root: &str) -> Vec<Value> {
    let store = gw.engine.sessions();
    let board = crate::work_ledger::WorkLedger::new(store.root()).fold(root);
    crews::worker_tree(store, root)
        .into_iter()
        .map(|(depth, m)| {
            let live = lifecycle::global().status(&m.id);
            let state = if m.closed {
                "closed"
            } else if live.running || gw.turns.lock().unwrap().contains_key(&m.id) {
                "working"
            } else {
                "idle"
            };
            let item = board
                .items
                .values()
                .find(|i| i.worker_session.as_deref() == Some(m.id.as_str()));
            json!({
                "id": m.id, "depth": depth, "agent": m.agent, "title": m.title, "state": state,
                "created": m.created.to_rfc3339(), "updated": m.updated.to_rfc3339(),
                "messages": store.load(&m.id).map(|h| h.len()).unwrap_or(0),
                "item": item.map(|i| json!({"id": i.item_id, "title": i.title, "state": i.state,
                    "worker_status": i.worker.status})),
            })
        })
        .collect()
}

fn crew_show(gw: &Gateway, name: &str) -> Response {
    let set = settings(gw);
    let state = state_dir(gw);
    let Some(def) = set.crews.get(name) else {
        // A conductor root session: its workers and work board.
        if valid_ident(name) {
            if let Ok(root) = gw.engine.sessions().resolve(name) {
                return Response::json(
                    200,
                    &json!({"root": root, "workers": worker_rows(gw, &root)}),
                );
            }
        }
        return not_found("crew");
    };
    let mut row = crew_row(gw, &set, name, def);
    match crews::resolve(&set, &state, name) {
        Ok(b) => {
            row["binding"] = json!({
                "crew": b.crew, "template": b.template, "workspace": b.workspace,
                "memory_store": b.memory_store, "memory_dir": b.memory_dir,
                "model": b.model, "backend": b.backend,
            });
            let facts = crate::store::memory::MemoryStore::new(&b.memory_dir)
                .list()
                .unwrap_or_default();
            row["memory"] = json!(facts);
        }
        Err(e) => row["binding_error"] = json!(format!("{e:#}")),
    }
    row["rules"] = json!(crews::members::rules(&state, name));
    row["briefing"] = json!(crews::members::briefing(&state, name));
    let act = crews::read_activity(&state, name);
    row["activity"] = json!(act[act.len().saturating_sub(30)..]);
    row["workers"] = match row["thread_session"].as_str() {
        Some(t) => json!(worker_rows(gw, t)),
        None => json!([]),
    };
    Response::json(200, &row)
}

fn opt_patch(b: &Map<String, Value>, k: &str) -> Result<Option<String>, Response> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(String::new())),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(Value::Bool(v)) if k == "show_sessions_in_list" => Ok(Some(v.to_string())),
        Some(_) => Err(bad(
            &format!("invalid_{k}"),
            &format!("`{k}` must be a string"),
        )),
    }
}

fn crew_upsert(gw: &Gateway, req: &Request) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = match str_of(&b, "name") {
        Ok(Some(n)) => n.trim().to_string(),
        Ok(None) => return bad("missing_name", "`name` is required"),
        Err(r) => return r,
    };
    if let Err(e) = crews::valid_name(&name) {
        return bad("invalid_name", &format!("{e:#}"));
    }
    let mut p = CrewPatch::default();
    for (k, slot) in [
        ("agent", &mut p.agent),
        ("description", &mut p.description),
        ("triggers", &mut p.triggers),
        ("workspace", &mut p.workspace),
        ("memory_store", &mut p.memory_store),
        ("model", &mut p.model),
        ("display_name", &mut p.display_name),
        ("backend", &mut p.backend),
        ("session_color", &mut p.session_color),
        ("show_sessions_in_list", &mut p.show_sessions_in_list),
    ] {
        match opt_patch(&b, k) {
            Ok(v) => *slot = v,
            Err(r) => return r,
        }
    }
    if let Some(be) = p.backend.as_deref().filter(|s| !s.is_empty()) {
        if !matches!(be, "bedrock" | "claude") {
            return bad("invalid_backend", "`backend` must be bedrock or claude");
        }
    }
    if let Some(a) = p.agent.as_deref().filter(|s| !s.is_empty()) {
        if gw.engine.load_agent(&gw.cwd, a).is_err() && !a.starts_with(crews::PREFIX) {
            return bad("unknown_agent", &format!("no agent template `{a}`"));
        }
    }
    let exists = settings(gw).crews.contains_key(&name);
    let path = config_path(gw);
    let mut changed: Vec<String> = vec![];
    let r = crate::config_layers::edit_table(&path, |t| {
        if exists {
            changed = crews::members::update_crew(t, &name, &p)?;
        } else {
            let non_empty = |o: &Option<String>| o.clone().filter(|s| !s.trim().is_empty());
            let def = CrewDef {
                agent: non_empty(&p.agent),
                description: p.description.clone().unwrap_or_default().trim().to_string(),
                triggers: p.triggers.clone().unwrap_or_default().trim().to_string(),
                workspace: non_empty(&p.workspace),
                memory_store: non_empty(&p.memory_store),
                model: non_empty(&p.model),
                display_name: non_empty(&p.display_name),
                backend: non_empty(&p.backend),
                session_color: non_empty(&p.session_color),
                show_sessions_in_list: p.show_sessions_in_list.as_deref().map(|v| v == "true"),
                source: Some("mine".into()),
                ..Default::default()
            };
            if let Some(s) = &def.memory_store {
                crews::valid_name(s)?;
            }
            if let Some(c) = &def.session_color {
                if !(c.len() == 7 && c.starts_with('#')) {
                    anyhow::bail!("session_color must look like #rrggbb");
                }
            }
            crews::add_crew_to(t, &name, &def)?;
            changed = vec!["created".into()];
        }
        Ok(())
    });
    match r {
        Ok(()) => Response::json(
            if exists { 200 } else { 201 },
            &json!({"ok": true, "name": name, "created": !exists, "changed": changed}),
        ),
        Err(e) => bad("invalid_crew", &format!("{e:#}")),
    }
}

fn crew_delete(gw: &Gateway, name: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    let mut removed = false;
    match crate::config_layers::edit_table(&config_path(gw), |t| {
        removed = crews::remove_crew_from(t, name);
        Ok(())
    }) {
        Ok(()) if removed => Response::json(
            200,
            &json!({"ok": true, "note": "its memory store and thread are kept"}),
        ),
        Ok(()) => coded(
            409,
            "not_removable",
            "this crew is defined in a project config, not the user config",
        ),
        Err(e) => internal(e),
    }
}

fn crew_rule_add(gw: &Gateway, req: &Request, name: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let text = match text_of(&b, "text") {
        Ok(t) => t,
        Err(r) => return r,
    };
    match crews::members::add_rule(&state_dir(gw), name, &text) {
        Ok(n) => Response::json(
            200,
            &json!({"ok": true, "count": n, "rules": crews::members::rules(&state_dir(gw), name)}),
        ),
        Err(e) => bad("invalid_rule", &format!("{e:#}")),
    }
}

fn crew_rule_rm(gw: &Gateway, name: &str, n: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    let Ok(n) = n.parse::<usize>() else {
        return bad("invalid_rule", "rule number must be a positive integer");
    };
    match crews::members::remove_rule(&state_dir(gw), name, n) {
        Ok(gone) => Response::json(
            200,
            &json!({"ok": true, "removed": gone, "rules": crews::members::rules(&state_dir(gw), name)}),
        ),
        Err(e) => bad("invalid_rule", &format!("{e:#}")),
    }
}

fn crew_briefing_set(gw: &Gateway, req: &Request, name: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    // An empty briefing is a valid way to clear it.
    let text = match str_of(&b, "text") {
        Ok(Some(t)) => crate::redact::redact(t),
        Ok(None) => return bad("missing_field", "`text` is required"),
        Err(r) => return r,
    };
    match crews::members::set_briefing(&state_dir(gw), name, &text) {
        Ok(()) => Response::json(200, &json!({"ok": true})),
        Err(e) => bad("invalid_briefing", &format!("{e:#}")),
    }
}

fn crew_memory_add(gw: &Gateway, req: &Request, name: &str) -> Response {
    let set = settings(gw);
    if !set.crews.contains_key(name) {
        return not_found("crew");
    }
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let text = match text_of(&b, "text") {
        Ok(t) => crate::redact::redact(&t),
        Err(r) => return r,
    };
    let kind = match str_of(&b, "kind") {
        Ok(k) => k.unwrap_or("note").to_string(),
        Err(r) => return r,
    };
    let binding = match crews::resolve(&set, &state_dir(gw), name) {
        Ok(b) => b,
        Err(e) => return bad("binding_error", &format!("{e:#}")),
    };
    match crate::store::memory::MemoryStore::new(&binding.memory_dir).add(
        &kind,
        &text,
        vec![],
        None,
    ) {
        Ok(e) => Response::json(200, &json!({"ok": true, "entry": e})),
        Err(e) => internal(e),
    }
}

fn crew_pause(gw: &Gateway, name: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    match crews::members::pause(&gw.engine, name, &gw.cwd) {
        Ok(n) => Response::json(200, &json!({"ok": true, "paused": true, "cancelled": n})),
        Err(e) => bad("pause_failed", &format!("{e:#}")),
    }
}

fn crew_resume(gw: &Arc<Gateway>, name: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    match crews::members::resume(&gw.engine, name) {
        Ok(was) => {
            // Messages that queued while paused run now (the turn drains the rest).
            let mut started = false;
            if was {
                if let Some(sid) = thread_session_id(&state_dir(gw), name) {
                    if !running(gw, &sid) {
                        if let Some(q) = lifecycle::global().pop_queued(&sid) {
                            started = start_turn(gw, &sid, &q.text).is_ok();
                        }
                    }
                }
            }
            Response::json(
                200,
                &json!({"ok": true, "paused": false, "was_paused": was, "started_queued": started}),
            )
        }
        Err(e) => bad("resume_failed", &format!("{e:#}")),
    }
}

async fn crew_message(gw: &Arc<Gateway>, req: &Request, name: &str) -> Response {
    if !settings(gw).crews.contains_key(name) {
        return not_found("crew");
    }
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let text = match text_of(&b, "text") {
        Ok(t) => crate::redact::redact(&t),
        Err(r) => return r,
    };
    let mode = match str_of(&b, "mode") {
        Ok(None) | Ok(Some("queue")) => SendMode::Queue,
        Ok(Some("steer")) => SendMode::Steer,
        Ok(Some(_)) => return bad("invalid_mode", "`mode` must be queue or steer"),
        Err(r) => return r,
    };
    let meta = match crews::thread_session(&gw.engine, name, &gw.cwd, Some("dashboard")) {
        Ok(m) => m,
        Err(e) => return bad("thread_unavailable", &format!("{e:#}")),
    };
    let paused = crews::members::is_paused(&state_dir(gw), name);
    if paused || running(gw, &meta.id) {
        return match crews::message_member(
            &gw.engine,
            name,
            &text,
            mode,
            &gw.cwd,
            Some("dashboard"),
        ) {
            Ok(d) => Response::json(
                202,
                &json!({"session": d.session, "queued": !d.started, "paused": paused, "result": d.result}),
            ),
            Err(e) => coded(409, "not_deliverable", &format!("{e:#}")),
        };
    }
    crews::record_activity(
        &state_dir(gw),
        name,
        json!({"via": "dashboard", "session": meta.id}),
    );
    let mut nb = b.clone();
    nb.insert("text".into(), json!(text));
    let sub = Request {
        method: "POST".into(),
        path: format!("/api/sessions/{}/turns", meta.id),
        query: req.query.clone(),
        headers: req.headers.clone(),
        body: serde_json::to_vec(&Value::Object(nb)).unwrap_or_default(),
        peer: req.peer,
    };
    let mut resp = super::turn(gw, &sub, &meta.id).await;
    if let Body::Bytes(bytes) = &resp.body {
        if let Ok(Value::Object(mut o)) = serde_json::from_slice::<Value>(bytes) {
            o.insert("session".into(), json!(meta.id));
            resp.body = Body::Bytes(serde_json::to_vec(&Value::Object(o)).unwrap_or_default());
        }
    }
    resp
}

fn crew_conduct(gw: &Arc<Gateway>, req: &Request) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let goal = match text_of(&b, "goal") {
        Ok(t) => crate::redact::redact(&t),
        Err(r) => return r,
    };
    let conductor = settings(gw).conductor().to_string();
    let meta = match gw.engine.new_session(Some(&conductor), &gw.cwd) {
        Ok(m) => m,
        Err(e) => return bad("conductor_unavailable", &format!("{e:#}")),
    };
    let title = format!("conductor: {}", clip(&goal, 60));
    let _ = gw
        .engine
        .sessions()
        .update_meta(&meta.id, |m| m.title = title);
    if let Err(r) = start_turn(gw, &meta.id, &goal) {
        return r;
    }
    Response::json(
        202,
        &json!({"ok": true, "session": meta.id, "conductor": conductor, "goal": goal}),
    )
}

fn crew_timeline(gw: &Gateway, name: &str) -> Response {
    let state = state_dir(gw);
    let store = gw.engine.sessions();
    let root = if settings(gw).crews.contains_key(name) {
        match thread_session_id(&state, name) {
            Some(s) => s,
            None => {
                return Response::json(
                    200,
                    &json!({"root": null, "goal": null, "workers": [], "events": []}),
                )
            }
        }
    } else if valid_ident(name) {
        match store.resolve(name) {
            Ok(r) => r,
            Err(_) => return not_found("crew or session"),
        }
    } else {
        return not_found("crew or session");
    };
    let mut events: Vec<(String, Value)> = vec![];
    for (_, m) in crews::worker_tree(store, &root) {
        let n = store.load(&m.id).map(|h| h.len()).unwrap_or(0);
        events.push((
            m.created.to_rfc3339(),
            json!({"kind": "lane_open", "session": m.id, "agent": m.agent, "text": format!("lane {} ({}) opened", m.id, m.agent)}),
        ));
        events.push((
            m.updated.to_rfc3339(),
            json!({"kind": "lane_activity", "session": m.id, "text": format!("lane {} last activity, {n} message(s)", m.id)}),
        ));
    }
    let board = crate::work_ledger::WorkLedger::new(store.root()).fold(&root);
    for it in board.items.values() {
        let mut evs: Vec<_> = vec![];
        if let Ok(v) = serde_json::to_value(it) {
            if let Some(a) = v.get("events").and_then(|e| e.as_array()) {
                evs = a.clone();
            }
        }
        for e in evs {
            let at = e["at"].as_str().unwrap_or("").to_string();
            events.push((
                at.clone(),
                json!({"kind": "handoff", "item": it.item_id, "action": e["action"], "actor": e["actor"],
                       "data": e["data"], "text": format!("handoff {} {} by {}", it.item_id, e["action"].as_str().unwrap_or(""), e["actor"].as_str().unwrap_or(""))}),
            ));
        }
    }
    events.sort_by(|a, b| a.0.cmp(&b.0));
    let evs: Vec<Value> = events
        .into_iter()
        .map(|(ts, mut v)| {
            v["ts"] = json!(ts);
            v
        })
        .collect();
    Response::json(
        200,
        &json!({
            "root": root, "goal": board.goal, "round": board.round,
            "items": board.items.values().map(|i| json!({"id": i.item_id, "title": i.title, "state": i.state, "worker_session": i.worker_session})).collect::<Vec<_>>(),
            "workers": worker_rows(gw, &root), "events": evs,
        }),
    )
}

// ---------------------------------------------------------------------------------------------
// channels

fn hub(gw: &Gateway) -> &Hub {
    gw.dash
        .app
        .hub
        .get_or_init(|| Hub::default_for(gw.engine.clone()))
}

fn chan_summary(c: &crate::channel::Channel) -> Value {
    json!({
        "id": c.id, "topic": c.topic, "cwd": c.cwd, "created": c.created.to_rfc3339(),
        "orchestrator": c.orchestrator_id, "max_exchanges": c.max_exchanges,
        "members": c.members.iter().map(|m| json!({
            "id": m.id, "agent": m.agent, "role": m.role, "task": m.task,
            "orchestrator": m.orchestrator, "listen": m.listen, "state": m.state.as_str(),
            "session_id": m.session_id,
        })).collect::<Vec<_>>(),
        "message_count": c.messages.len(),
        "last_message_at": c.messages.last().map(|m| m.ts.to_rfc3339()),
    })
}

fn user_cfg_table(gw: &Gateway) -> Option<toml::Table> {
    std::fs::read_to_string(config_path(gw))
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok())
}

fn channel_list(gw: &Gateway) -> Response {
    let h = hub(gw);
    let s = ChannelSettings::load().clamped();
    let presets = crate::channel::presets_from(user_cfg_table(gw).as_ref());
    Response::json(
        200,
        &json!({
            "channels": h.list().iter().map(chan_summary).collect::<Vec<_>>(),
            "settings": {"max_channels": s.max_channels, "max_channel_agents": s.max_channel_agents, "max_exchanges": s.max_exchanges},
            "presets": presets.iter().map(|(k, p)| json!({"name": k, "members": p.members, "orchestrator": p.orchestrator, "tasks": p.tasks})).collect::<Vec<_>>(),
        }),
    )
}

fn parse_listen(b: &Map<String, Value>) -> Result<Option<ListenMode>, Response> {
    match str_of(b, "listen")? {
        None | Some("") => Ok(None),
        Some(s) => s
            .parse()
            .map(Some)
            .map_err(|e| bad("invalid_listen", &format!("{e:#}"))),
    }
}

fn channel_create(gw: &Gateway, req: &Request) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let topic = match text_of(&b, "topic") {
        Ok(t) => t,
        Err(r) => return r,
    };
    let mut specs: Vec<AgentSpec> = vec![];
    let mut orchestrator = match str_of(&b, "orchestrator") {
        Ok(o) => o.map(String::from),
        Err(r) => return r,
    };
    if let Some(name) = b
        .get("preset")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let Some(p) = crate::channel::presets_from(user_cfg_table(gw).as_ref()).remove(name) else {
            return bad("unknown_preset", &format!("no channel preset `{name}`"));
        };
        for m in &p.members {
            let (id, agent) = m.split_once('=').unwrap_or((m.as_str(), "dev-team"));
            let mut s = AgentSpec::new(id.trim(), agent.trim());
            if let Some(t) = p.tasks.get(id.trim()) {
                s.task = t.clone();
            }
            specs.push(s);
        }
        orchestrator = orchestrator.or(p.orchestrator);
    }
    if let Some(Value::Array(ms)) = b.get("members") {
        for m in ms {
            let Value::Object(mo) = m else {
                return bad("invalid_members", "each member must be an object");
            };
            let id = match str_of(mo, "id") {
                Ok(Some(i)) => i.trim().to_string(),
                Ok(None) => return bad("missing_member_id", "each member needs an `id`"),
                Err(r) => return r,
            };
            if let Err(e) = crews::valid_name(&id) {
                return bad("invalid_member_id", &format!("{e:#}"));
            }
            let agent = match str_of(mo, "agent") {
                Ok(a) => a
                    .filter(|a| !a.trim().is_empty())
                    .unwrap_or("dev-team")
                    .trim()
                    .to_string(),
                Err(r) => return r,
            };
            let mut s = AgentSpec::new(&id, &agent);
            match (str_of(mo, "role"), str_of(mo, "task"), parse_listen(mo)) {
                (Ok(r), Ok(t), Ok(l)) => {
                    if let Some(r) = r.filter(|r| !r.trim().is_empty()) {
                        s.role = r.trim().to_string();
                    }
                    s.task = t.unwrap_or("").trim().to_string();
                    if let Some(l) = l {
                        s.listen = l;
                    }
                }
                (Err(r), ..) | (_, Err(r), _) | (_, _, Err(r)) => return r,
            }
            s.orchestrator = mo
                .get("orchestrator")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            specs.retain(|x| !x.id.eq_ignore_ascii_case(&id));
            specs.push(s);
        }
    }
    if specs.is_empty() {
        return bad("missing_members", "give `members` or a `preset`");
    }
    if let Some(o) = &orchestrator {
        match specs.iter_mut().find(|s| s.id.eq_ignore_ascii_case(o)) {
            Some(s) => s.orchestrator = true,
            None => {
                return bad(
                    "unknown_orchestrator",
                    "orchestrator is not among the members",
                )
            }
        }
    }
    match hub(gw).create(&topic, specs, &gw.cwd) {
        Ok(id) => Response::json(201, &json!({"ok": true, "id": id})),
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("channel_limit_reached") {
                coded(409, "channel_limit_reached", &m)
            } else {
                bad("invalid_channel", &m)
            }
        }
    }
}

fn channel_show(gw: &Gateway, req: &Request, id: &str) -> Response {
    let h = hub(gw);
    let Ok(cid) = h.resolve(id) else {
        return not_found("channel");
    };
    let Ok(c) = h.get(&cid) else {
        return not_found("channel");
    };
    let limit = q_usize(req, "limit", MESSAGE_CAP, MESSAGE_CAP);
    let since = req
        .query
        .get("since")
        .filter(|s| !s.is_empty())
        .map(String::as_str);
    let msgs: Vec<&crate::channel::ChannelMessage> = c.since(since, limit);
    let busy = c
        .members
        .iter()
        .filter(|m| m.state == crate::channel::AgentState::Working)
        .count();
    let mut sum = chan_summary(&c);
    sum["messages"] = json!(msgs);
    sum["busy"] = json!(busy);
    sum["exchange_counts"] = json!(c.exchange_counts);
    Response::json(200, &sum)
}

fn channel_post(gw: &Gateway, req: &Request, id: &str) -> Response {
    let h = hub(gw);
    let Ok(cid) = h.resolve(id) else {
        return not_found("channel");
    };
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let text = match text_of(&b, "text") {
        Ok(t) => crate::redact::redact(&t),
        Err(r) => return r,
    };
    let sender = match str_of(&b, "sender") {
        Ok(s) => s
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(crate::channel::HUMAN)
            .trim()
            .to_string(),
        Err(r) => return r,
    };
    let reply_to = match str_of(&b, "reply_to") {
        Ok(r) => r.filter(|s| !s.is_empty()).map(String::from),
        Err(r) => return r,
    };
    // A restored channel's members start `done`; posting wakes them.
    if let Err(e) = h.activate(&cid) {
        return internal(e);
    }
    match h.post(
        &cid,
        Post {
            sender,
            text,
            reply_to,
            ..Default::default()
        },
    ) {
        Ok(m) => {
            gw.broker
                .publish(json!({"type": "channel_message", "channel": cid, "message": m.id}));
            Response::json(202, &json!({"ok": true, "message": m}))
        }
        Err(e) => bad("post_failed", &format!("{e:#}")),
    }
}

fn channel_close(gw: &Gateway, id: &str) -> Response {
    let h = hub(gw);
    let Ok(cid) = h.resolve(id) else {
        return not_found("channel");
    };
    match h.close(&cid) {
        Ok(()) => Response::json(200, &json!({"ok": true, "id": cid})),
        Err(e) => internal(e),
    }
}
