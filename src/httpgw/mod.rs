//! HTTP/SSE gateway: session CRUD, streaming turns, approvals, token auth, route-access labels
//! and a single-file web dashboard. Plain tokio TCP (no web framework); one request per
//! connection. Start with `dev-team gateway --listen 127.0.0.1:7878`.
pub mod approvals;
pub mod auth;
pub mod http;
pub mod route_access;

use crate::cron::CronStore;
use crate::ctl::CancelToken;
use crate::engine::Engine;
use crate::store::sel::{SecurityEvent, Sel};
use crate::types::Event;
use anyhow::Result;
use approvals::ApprovalBroker;
use auth::{Auth, AuthError, Claims, Kind};
use http::{sse_frame, Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

/// Routes reachable without credentials: the static dashboard shell and the liveness probe.
const PUBLIC: &[(&str, &str)] = &[("GET", "/"), ("GET", "/api/health")];

/// Every route the router serves, by `(METHOD, pattern)`. Must stay equal to `route_access::ROUTES`.
const REGISTERED: &[(&str, &str)] = &[
    ("GET", "/"),
    ("GET", "/api/health"),
    ("GET", "/api/routes"),
    ("POST", "/api/auth/link"),
    ("POST", "/api/auth/logout"),
    ("GET", "/api/agents"),
    ("GET", "/api/sessions"),
    ("POST", "/api/sessions"),
    ("GET", "/api/sessions/{id}"),
    ("DELETE", "/api/sessions/{id}"),
    ("POST", "/api/sessions/{id}/turns"),
    ("POST", "/api/sessions/{id}/cancel"),
    ("GET", "/api/approvals"),
    ("POST", "/api/approvals/{id}"),
    ("GET", "/api/events"),
    ("GET", "/api/memory"),
    ("GET", "/api/cron"),
];

pub struct Gateway {
    pub engine: Engine,
    pub auth: Auth,
    pub broker: Arc<ApprovalBroker>,
    /// Working root: sessions created over HTTP must live inside it.
    pub cwd: PathBuf,
    pub cron: CronStore,
    pub sel: Option<Sel>,
    /// True when bound to a loopback address: enforces a loopback `Host` header (DNS rebinding).
    pub loopback_only: bool,
    turns: Mutex<HashMap<String, CancelToken>>,
}

impl Gateway {
    pub fn new(
        engine: Engine,
        auth: Auth,
        broker: Arc<ApprovalBroker>,
        cwd: &Path,
        cron: CronStore,
        sel: Option<Sel>,
        loopback_only: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            engine,
            auth,
            broker,
            cwd: cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()),
            cron,
            sel,
            loopback_only,
            turns: Mutex::new(HashMap::new()),
        })
    }
}

pub fn is_loopback_addr(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr);
    matches!(
        host.trim_matches(|c| c == '[' || c == ']'),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// Bind and serve until `stop` flips to true. Returns the bound address via `bound` first.
pub async fn serve(gw: Arc<Gateway>, listener: TcpListener, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            acc = listener.accept() => {
                let Ok((sock, _peer)) = acc else { continue };
                let gw = gw.clone();
                tokio::spawn(async move { handle_conn(gw, sock).await });
            }
        }
    }
}

async fn handle_conn(gw: Arc<Gateway>, mut sock: tokio::net::TcpStream) {
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        http::read_request(&mut sock),
    )
    .await;
    let resp = match read {
        Ok(Ok(req)) => {
            let head_only = req.method == "HEAD";
            let resp = handle(&gw, req).await;
            let _ = http::write_response(&mut sock, resp, head_only).await;
            return;
        }
        Ok(Err(http::ReadError::Reject(code, msg))) => Response::error(code, "bad_request", &msg),
        _ => return,
    };
    let _ = http::write_response(&mut sock, resp, false).await;
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn host_name(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
}

fn session_cookie(tok: &str) -> String {
    format!(
        "{}={tok}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        auth::COOKIE,
        auth::SESSION_TTL_SECS
    )
}

fn clear_cookie() -> String {
    format!(
        "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
        auth::COOKIE
    )
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Via {
    Bearer,
    Cookie,
    Query,
}

fn extract_cred(req: &Request) -> Option<(String, Via)> {
    if let Some(h) = req.header("authorization") {
        if let Some(t) = h
            .strip_prefix("Bearer ")
            .or_else(|| h.strip_prefix("bearer "))
        {
            return Some((t.trim().to_string(), Via::Bearer));
        }
    }
    if let Some(c) = req.cookie(auth::COOKIE) {
        return Some((c, Via::Cookie));
    }
    req.query.get("token").map(|t| (t.clone(), Via::Query))
}

fn match_route(method: &str, path: &str) -> Result<(&'static str, Vec<String>), Option<()>> {
    let m = if method == "HEAD" { "GET" } else { method };
    let mut path_known = false;
    for (rm, rp) in REGISTERED {
        if let Some(caps) = route_access::match_pattern(rp, path) {
            if *rm == m {
                return Ok((rp, caps));
            }
            path_known = true;
        }
    }
    Err(path_known.then_some(()))
}

fn audit(gw: &Gateway, action: &str, outcome: &str, who: &str, detail: &str) {
    if let Some(sel) = &gw.sel {
        let ev = SecurityEvent::new("gateway_http", action, outcome)
            .with_source("gateway")
            .with_resources(detail);
        let mut ev = ev;
        ev.caller_identity = who.to_string();
        let _ = sel.append(ev);
    }
}

pub async fn handle(gw: &Arc<Gateway>, req: Request) -> Response {
    let mut resp = handle_inner(gw, &req).await;
    resp.headers
        .push(("Cache-Control".into(), "no-store".into()));
    resp.headers.push(("X-Frame-Options".into(), "DENY".into()));
    resp.headers
        .push(("Referrer-Policy".into(), "no-referrer".into()));
    resp
}

async fn handle_inner(gw: &Arc<Gateway>, req: &Request) -> Response {
    // DNS-rebinding guard for loopback binds.
    if gw.loopback_only {
        if let Some(h) = req.header("host") {
            if !matches!(host_name(h), "127.0.0.1" | "localhost" | "::1") {
                return Response::error(403, "bad_host", "Host not allowed");
            }
        }
    }
    let (pattern, caps) = match match_route(&req.method, &req.path) {
        Ok(x) => x,
        Err(Some(())) => return Response::error(405, "method_not_allowed", "method not allowed"),
        Err(None) => return Response::error(404, "not_found", "no such route"),
    };
    let label = route_access::lookup(&req.method, pattern);
    let action = label.map(|l| l.action).unwrap_or("unlabelled.call");
    let is_public = PUBLIC
        .iter()
        .any(|(m, p)| *p == pattern && (*m == req.method || req.method == "HEAD"));
    let mutating = !matches!(req.method.as_str(), "GET" | "HEAD");

    // CSRF / origin barrier: a present Origin must match Host.
    if let (Some(o), Some(h)) = (req.header("origin"), req.header("host")) {
        let o_host = o.split("://").nth(1).unwrap_or(o);
        if o_host != h {
            audit(gw, action, "denied", "", "cross-origin");
            return Response::error(403, "bad_origin", "cross-origin request refused");
        }
    }

    let mut claims: Option<Claims> = None;
    let mut via = None;
    let mut set_cookie: Option<String> = None;
    if let Some((tok, v)) = extract_cred(req) {
        match gw.auth.verify(&tok, now()) {
            Ok(c) => {
                // A link token is only good in the query string (and master/session never are).
                let ok = match (&c, v) {
                    (
                        Claims::Signed {
                            kind: Kind::Link, ..
                        },
                        Via::Query,
                    ) => true,
                    (
                        Claims::Signed {
                            kind: Kind::Link, ..
                        },
                        _,
                    ) => false,
                    (Claims::Master, Via::Query)
                    | (
                        Claims::Signed {
                            kind: Kind::Session,
                            ..
                        },
                        Via::Query,
                    ) => false,
                    _ => true,
                };
                if ok {
                    if matches!(
                        c,
                        Claims::Signed {
                            kind: Kind::Link,
                            ..
                        }
                    ) {
                        set_cookie = Some(session_cookie(&gw.auth.mint_session(now())));
                    }
                    claims = Some(c);
                    via = Some(v);
                }
            }
            Err(AuthError::Expired)
            | Err(AuthError::Revoked)
            | Err(AuthError::Invalid)
            | Err(AuthError::Missing) => {}
        }
    }

    // Link exchange on the dashboard shell: set the cookie and strip the token from the URL.
    if pattern == "/" && req.method == "GET" {
        if let (Some(c), Some(Via::Query)) = (&set_cookie, via) {
            return Response::bytes(302, "text/plain", vec![])
                .with_header("Location", "/")
                .with_header("Set-Cookie", c);
        }
        return Response::html(DASHBOARD_HTML).with_header(
            "Content-Security-Policy",
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'",
        );
    }

    if !is_public {
        let Some(c) = &claims else {
            audit(gw, action, "denied", "", "unauthenticated");
            return Response::error(401, "unauthorized", "missing or invalid token")
                .with_header("WWW-Authenticate", "Bearer");
        };
        // Cookie-authenticated mutations must carry a matching Origin.
        if mutating && via == Some(Via::Cookie) && req.header("origin").is_none() {
            audit(gw, action, "denied", "cookie", "no-origin");
            return Response::error(403, "bad_origin", "Origin header required");
        }
        let _ = c;
    }
    let who = match &claims {
        Some(Claims::Master) => "master".to_string(),
        Some(Claims::Signed { nonce, .. }) => format!("session:{nonce}"),
        None => "anonymous".into(),
    };
    if mutating {
        audit(gw, action, "allowed", &who, &req.path);
    }

    let mut resp = dispatch(gw, req, pattern, caps, &claims, via).await;
    if let Some(c) = set_cookie {
        resp = resp.with_header("Set-Cookie", &c);
    }
    resp
}

fn bad(msg: &str) -> Response {
    Response::error(400, "bad_request", msg)
}

fn internal(e: anyhow::Error) -> Response {
    Response::error(500, "internal", &format!("{e:#}"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

async fn dispatch(
    gw: &Arc<Gateway>,
    req: &Request,
    pattern: &str,
    caps: Vec<String>,
    claims: &Option<Claims>,
    via: Option<Via>,
) -> Response {
    let m = if req.method == "HEAD" {
        "GET"
    } else {
        req.method.as_str()
    };
    let id = caps.first().cloned().unwrap_or_default();
    match (m, pattern) {
        ("GET", "/api/health") => Response::json(
            200,
            &json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "pending_approvals": gw.broker.list().len()}),
        ),
        ("GET", "/api/routes") => Response::json(200, &route_access::table_json()),
        ("POST", "/api/auth/link") => {
            if matches!(
                claims,
                Some(Claims::Signed {
                    kind: Kind::Link,
                    ..
                })
            ) {
                return Response::error(403, "forbidden", "a link token cannot mint links");
            }
            let ttl = req
                .json()
                .ok()
                .and_then(|b| b["ttl_secs"].as_i64())
                .unwrap_or(auth::LINK_TTL_SECS);
            let tok = gw.auth.mint_link(ttl, now());
            let host = req.header("host").unwrap_or("127.0.0.1");
            Response::json(
                200,
                &json!({"url": format!("http://{host}/?token={tok}"), "token": tok, "ttl_secs": ttl.clamp(1, auth::SESSION_TTL_SECS)}),
            )
        }
        ("POST", "/api/auth/logout") => {
            let all = req
                .json()
                .ok()
                .map(|b| b["all"] == json!(true))
                .unwrap_or(false);
            if all {
                if !matches!(claims, Some(Claims::Master)) {
                    return Response::error(
                        403,
                        "forbidden",
                        "only the master token may end all sessions",
                    );
                }
                gw.auth.revoke_all();
            } else if let Some(Claims::Signed { nonce, .. }) = claims {
                gw.auth.revoke_nonce(nonce);
            }
            let _ = via;
            Response::json(200, &json!({"ok": true})).with_header("Set-Cookie", &clear_cookie())
        }
        ("GET", "/api/agents") => {
            let v: Vec<Value> = gw
                .engine
                .list_agents(&gw.cwd)
                .iter()
                .map(|a| json!({"name": a.name, "description": a.description, "backend": a.backend, "model": a.model}))
                .collect();
            Response::json(200, &json!(v))
        }
        ("GET", "/api/sessions") => match gw.engine.sessions().list() {
            Ok(list) => {
                let limit: usize = req
                    .query
                    .get("limit")
                    .and_then(|l| l.parse().ok())
                    .unwrap_or(100);
                let busy = gw.turns.lock().unwrap();
                let v: Vec<Value> = list
                    .into_iter()
                    .filter(|s| {
                        req.query.get("closed").map(|c| c == "1").unwrap_or(false) || !s.closed
                    })
                    .take(limit.min(1000))
                    .map(|s| {
                        let mut j = serde_json::to_value(&s).unwrap_or(json!({}));
                        j["running"] = json!(busy.contains_key(&s.id));
                        j
                    })
                    .collect();
                Response::json(200, &json!(v))
            }
            Err(e) => internal(e),
        },
        ("POST", "/api/sessions") => {
            let body = match req.json() {
                Ok(b) => b,
                Err(e) => return bad(&e.to_string()),
            };
            let cwd =
                match body["cwd"].as_str() {
                    None | Some("") => gw.cwd.clone(),
                    Some(p) => match PathBuf::from(p).canonicalize() {
                        Ok(c) if c.is_dir() && c.starts_with(&gw.cwd) => c,
                        _ => return bad(
                            "cwd must be an existing directory inside the gateway's working root",
                        ),
                    },
                };
            match gw
                .engine
                .new_session(body["agent"].as_str().filter(|a| !a.is_empty()), &cwd)
            {
                Ok(meta) => Response::json(201, &serde_json::to_value(&meta).unwrap_or(json!({}))),
                Err(e) => bad(&format!("{e:#}")),
            }
        }
        ("GET", "/api/sessions/{id}") => {
            if !valid_id(&id) {
                return bad("invalid session id");
            }
            let Ok(meta) = gw.engine.sessions().meta(&id) else {
                return Response::error(404, "not_found", "no such session");
            };
            let msgs = gw.engine.sessions().load(&id).unwrap_or_default();
            let limit: usize = req
                .query
                .get("limit")
                .and_then(|l| l.parse().ok())
                .unwrap_or(200);
            let skip = msgs.len().saturating_sub(limit);
            let running = gw.turns.lock().unwrap().contains_key(&id);
            Response::json(
                200,
                &json!({"meta": meta, "messages": &msgs[skip..], "total": msgs.len(), "running": running}),
            )
        }
        ("DELETE", "/api/sessions/{id}") => {
            if !valid_id(&id) || gw.engine.sessions().meta(&id).is_err() {
                return Response::error(404, "not_found", "no such session");
            }
            if gw.turns.lock().unwrap().contains_key(&id) {
                return Response::error(409, "busy", "a turn is running; cancel it first");
            }
            match gw.engine.sessions().remove(&id) {
                Ok(()) => Response::json(200, &json!({"ok": true})),
                Err(e) => internal(e),
            }
        }
        ("POST", "/api/sessions/{id}/turns") => turn(gw, req, &id).await,
        ("POST", "/api/sessions/{id}/cancel") => {
            let tok = gw.turns.lock().unwrap().get(&id).cloned();
            match tok {
                Some(t) => {
                    t.cancel();
                    Response::json(200, &json!({"cancelled": true}))
                }
                None => Response::json(200, &json!({"cancelled": false})),
            }
        }
        ("GET", "/api/approvals") => Response::json(200, &json!(gw.broker.list())),
        ("POST", "/api/approvals/{id}") => {
            let body = match req.json() {
                Ok(b) => b,
                Err(e) => return bad(&e.to_string()),
            };
            let Some(approve) = body["approve"].as_bool() else {
                return bad("`approve` (boolean) is required");
            };
            if gw
                .broker
                .resolve(&id, approve, body["always"] == json!(true))
            {
                Response::json(200, &json!({"ok": true, "approved": approve}))
            } else {
                Response::error(404, "not_found", "no such pending approval")
            }
        }
        ("GET", "/api/events") => {
            let (tx, rx) = mpsc::channel::<String>(64);
            let mut sub = gw.broker.subscribe();
            let initial = gw.broker.list();
            tokio::spawn(async move {
                for a in initial {
                    let mut a = a;
                    a["type"] = json!("approval");
                    if tx.send(sse_frame("approval", &a)).await.is_err() {
                        return;
                    }
                }
                while let Ok(ev) = sub.recv().await {
                    let name = ev["type"].as_str().unwrap_or("event").to_string();
                    if tx.send(sse_frame(&name, &ev)).await.is_err() {
                        return;
                    }
                }
            });
            Response::sse(rx)
        }
        ("GET", "/api/memory") => match gw.engine.memory().list() {
            Ok(mut v) => {
                v.reverse();
                v.truncate(
                    req.query
                        .get("limit")
                        .and_then(|l| l.parse().ok())
                        .unwrap_or(200),
                );
                Response::json(200, &json!(v))
            }
            Err(e) => internal(e),
        },
        ("GET", "/api/cron") => {
            let jobs = gw.cron.list().unwrap_or_default();
            let hist = gw.cron.history(None, 30).unwrap_or_default();
            Response::json(200, &json!({"jobs": jobs, "history": hist}))
        }
        _ => Response::error(404, "not_found", "no such route"),
    }
}

fn event_json(ev: &Event) -> (&'static str, Value) {
    match ev {
        Event::Text(t) => ("text", json!({"text": t})),
        Event::Thinking(t) => ("thinking", json!({"text": t})),
        Event::Retract => ("retract", json!({})),
        Event::ToolStart { id, name, input } => (
            "tool_start",
            json!({"id": id, "name": name, "input": input}),
        ),
        Event::ToolEnd {
            id,
            output,
            is_error,
        } => {
            let out: String = output.chars().take(8000).collect();
            (
                "tool_end",
                json!({"id": id, "output": out, "is_error": is_error}),
            )
        }
        Event::Usage(u) => ("usage", serde_json::to_value(u).unwrap_or(json!({}))),
        Event::Notice(n) => ("notice", json!({"text": n})),
        Event::Context { used, window, pct } => (
            "context",
            json!({"used": used, "window": window, "pct": pct}),
        ),
        Event::Stats(s) => ("stats", serde_json::to_value(s).unwrap_or(json!({}))),
    }
}

async fn turn(gw: &Arc<Gateway>, req: &Request, id: &str) -> Response {
    if !valid_id(id) || gw.engine.sessions().meta(id).is_err() {
        return Response::error(404, "not_found", "no such session");
    }
    let body = match req.json() {
        Ok(b) => b,
        Err(e) => return bad(&e.to_string()),
    };
    let Some(text) = body["text"].as_str().filter(|t| !t.trim().is_empty()) else {
        return bad("`text` is required");
    };
    let text = text.to_string();
    let stream = req.wants_sse() || body["stream"] == json!(true);
    let cancel = CancelToken::new();
    {
        let mut t = gw.turns.lock().unwrap();
        if t.contains_key(id) {
            return Response::error(409, "busy", "a turn is already running in this session");
        }
        t.insert(id.to_string(), cancel.clone());
    }
    let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
    let g2 = gw.clone();
    let sid = id.to_string();
    let handle = tokio::spawn(async move {
        let r = g2
            .engine
            .run_turn_cancellable(&sid, &text, etx, cancel)
            .await;
        g2.turns.lock().unwrap().remove(&sid);
        r
    });
    let result_json = |r: anyhow::Result<crate::types::TurnResult>| match r {
        Ok(r) => ("done", json!({"text": r.text, "usage": r.usage})),
        Err(e) => ("error", json!({"message": format!("{e:#}")})),
    };
    if !stream {
        while erx.recv().await.is_some() {}
        return match handle.await {
            Ok(r) => {
                let (k, v) = result_json(r);
                Response::json(if k == "done" { 200 } else { 500 }, &v)
            }
            Err(e) => internal(anyhow::anyhow!("turn task failed: {e}")),
        };
    }
    let (tx, rx) = mpsc::channel::<String>(256);
    let mut approvals = gw.broker.subscribe();
    let sid = id.to_string();
    tokio::spawn(async move {
        let mut alive = tx
            .send(sse_frame("session", &json!({"id": sid})))
            .await
            .is_ok();
        loop {
            tokio::select! {
                ev = erx.recv() => {
                    let Some(ev) = ev else { break };
                    if alive {
                        let (name, data) = event_json(&ev);
                        alive = tx.send(sse_frame(name, &data)).await.is_ok();
                    }
                }
                a = approvals.recv() => {
                    if let (Ok(a), true) = (a, alive) {
                        let name = a["type"].as_str().unwrap_or("approval").to_string();
                        alive = tx.send(sse_frame(&name, &a)).await.is_ok();
                    }
                }
            }
        }
        let (k, v) = match handle.await {
            Ok(r) => result_json(r),
            Err(e) => (
                "error",
                json!({"message": format!("turn task failed: {e}")}),
            ),
        };
        if alive {
            let _ = tx.send(sse_frame(k, &v)).await;
        }
    });
    Response::sse(rx)
}

/// Build the gateway, bind `listen`, and serve in the background. Returns the bound address and
/// the gateway handle (for minting links).
pub async fn start(
    engine_cfg: crate::config::Config,
    cwd: &Path,
    listen: &str,
    stop: watch::Receiver<bool>,
) -> Result<(std::net::SocketAddr, Arc<Gateway>)> {
    let listener = TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let broker = ApprovalBroker::new(approvals::DEFAULT_TIMEOUT);
    let engine = Engine::new(
        engine_cfg,
        Arc::new(approvals::HttpApprover(broker.clone())),
    );
    let configured = std::env::var("DEV_TEAM_GATEWAY_TOKEN").ok();
    let auth = Auth::load(&crate::paths::home(), configured)?;
    let gw = Gateway::new(
        engine,
        auth,
        broker,
        cwd,
        CronStore::default_location(),
        Some(Sel::default_location()),
        is_loopback_addr(listen),
    );
    tokio::spawn(serve(gw.clone(), listener, stop));
    Ok((addr, gw))
}

#[cfg(test)]
mod tests;
