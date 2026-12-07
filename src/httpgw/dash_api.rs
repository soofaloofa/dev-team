//! Dashboard API: cron CRUD, lessons, knowledge, heartbeat tasks, file search / completion / grep,
//! session search and transcript pages, steer / queue / side questions, notify inbox, usage,
//! status and config. Every route here sits behind the gateway's token check; handlers only add
//! input validation and containment (file routes never leave the session's working directory).
use super::auth::Claims;
use super::http::{sse_frame, Request, Response};
use super::Gateway;
use crate::cron::{JobPatch, NewJob, Schedule};
use crate::ctl::CancelToken;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub const LESSON_LIST_LIMIT: i64 = 50;
pub const LESSON_LIST_LIMIT_MAX: i64 = 500;
pub const LESSON_LIST_OFFSET_MAX: i64 = 100_000_000;
const MESSAGES_LIMIT: i64 = 50;
const MESSAGES_LIMIT_MAX: i64 = 500;
const MAX_TEXT: usize = 20_000;

/// Locations of the stores the dashboard reads that are not owned by the engine. Defaults are the
/// real home-directory files; tests point them at a temp dir.
#[derive(Clone)]
pub struct DashPaths {
    pub knowledge_db: PathBuf,
    pub heartbeat: PathBuf,
    pub notify: PathBuf,
}

impl Default for DashPaths {
    fn default() -> Self {
        Self {
            knowledge_db: crate::knowledge::db_path(),
            heartbeat: crate::heartbeat::heartbeat_file(),
            notify: crate::notify::inbox_file(),
        }
    }
}

struct SideEntry {
    cancel: CancelToken,
    asks: u32,
    busy: bool,
}

/// Mutable dashboard state held by the gateway.
#[derive(Default)]
pub struct DashState {
    paths: Mutex<Option<DashPaths>>,
    side: Mutex<HashMap<String, SideEntry>>,
    pub(crate) ext: super::dash_ext::ExtState,
    pub(crate) app: super::dash_app::AppState,
}

impl DashState {
    pub fn paths(&self) -> DashPaths {
        self.paths
            .lock()
            .unwrap()
            .get_or_insert_with(DashPaths::default)
            .clone()
    }
    pub fn set_paths(&self, p: DashPaths) {
        *self.paths.lock().unwrap() = Some(p);
    }
}

fn bad(msg: &str) -> Response {
    Response::error(400, "bad_request", msg)
}

fn coded(status: u16, code: &str, msg: &str) -> Response {
    Response::json(
        status,
        &json!({"error": {"code": code, "message": msg}, "code": code}),
    )
}

fn internal(e: anyhow::Error) -> Response {
    Response::error(500, "internal", &format!("{e:#}"))
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

/// An integer query parameter within `[min, max]` (clamped); a non-integer is a 400.
fn q_int(req: &Request, name: &str, default: i64, min: i64, max: i64) -> Result<i64, Response> {
    match req.query.get(name) {
        None => Ok(default),
        Some(v) if v.is_empty() => Ok(default),
        Some(v) => v
            .trim()
            .parse::<i64>()
            .map(|n| n.clamp(min, max))
            .map_err(|_| {
                coded(
                    400,
                    "invalid_pagination",
                    &format!("`{name}` must be an integer"),
                )
            }),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn job_json(j: &crate::cron::Job) -> Value {
    let mut v = serde_json::to_value(j).unwrap_or(json!({}));
    v["next_run"] = json!(j.next_run().map(|t| t.to_rfc3339()));
    v["never_runs"] = json!(Schedule::parse(&j.schedule)
        .map(|s| s.never_fires())
        .unwrap_or(false));
    v["failure_backoff_until"] = json!(j.failure_backoff_until().map(|t| t.to_rfc3339()));
    v["effective_timeout_secs"] = json!(j.timeout().as_secs());
    v
}

/// Validate a schedule, answering `invalid_cron` for a bad one.
fn check_schedule(s: &str) -> Result<Option<String>, Response> {
    let sched = Schedule::parse(s).map_err(|e| coded(400, "invalid_cron", &format!("{e:#}")))?;
    Ok(sched
        .never_fires()
        .then(|| "this schedule matches no calendar date, so the job will never run".to_string()))
}

fn str_field<'a>(b: &'a Value, k: &str) -> Result<Option<&'a str>, Response> {
    match b.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(coded(
            400,
            &format!("invalid_{k}"),
            &format!("`{k}` must be a string"),
        )),
    }
}

fn u64_field(b: &Value, k: &str) -> Result<Option<u64>, Response> {
    match b.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            coded(
                400,
                &format!("invalid_{k}"),
                &format!("`{k}` must be a non-negative integer"),
            )
        }),
    }
}

fn skip_dates(b: &Value) -> Result<Option<Vec<String>>, Response> {
    match b.get("skip_dates") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| x.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(|| coded(400, "invalid_skip_dates", "`skip_dates` must be strings")),
        Some(_) => Err(coded(
            400,
            "invalid_skip_dates",
            "`skip_dates` must be a list",
        )),
    }
}

/// Working root for file routes: the named session's cwd, else the gateway's root.
fn resolve_root(gw: &Gateway, req: &Request) -> Result<PathBuf, Response> {
    let root = match req.query.get("session").filter(|s| !s.is_empty()) {
        None => gw.cwd.clone(),
        Some(id) => {
            if !valid_id(id) {
                return Err(bad("invalid session id"));
            }
            let meta = gw
                .engine
                .sessions()
                .meta(id)
                .map_err(|_| Response::error(404, "not_found", "no such session"))?;
            meta.cwd
        }
    };
    root.canonicalize()
        .map_err(|_| bad("the working directory no longer exists"))
}

/// `sub` resolved under `root`, refusing anything that escapes it.
fn contained(root: &Path, sub: &str) -> Result<PathBuf, Response> {
    if sub.is_empty() || sub == "." {
        return Ok(root.to_path_buf());
    }
    let p = Path::new(sub);
    if p.is_absolute() && !p.starts_with(root) {
        return Err(Response::error(
            403,
            "forbidden",
            "path is outside the working directory",
        ));
    }
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let c = joined
        .canonicalize()
        .map_err(|_| Response::error(404, "not_found", "no such path"))?;
    if !c.starts_with(root) {
        return Err(Response::error(
            403,
            "forbidden",
            "path is outside the working directory",
        ));
    }
    Ok(c)
}

const GREP_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    ".cache",
];
const GREP_MAX_FILE: u64 = 1_000_000;
const GREP_MAX_FILES: usize = 20_000;

fn grep_tree(root: &Path, start: &Path, re: &regex::Regex, limit: usize) -> Vec<Value> {
    use crate::tools::gate::{Gate, Mode};
    let gate = Gate::new(Mode::Readonly, root);
    let began = std::time::Instant::now();
    let mut out = vec![];
    let mut files = 0usize;
    let walker = walkdir::WalkDir::new(start)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0
                || !(e.file_type().is_dir()
                    && GREP_SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        });
    for e in walker.flatten() {
        if out.len() >= limit || files >= GREP_MAX_FILES || began.elapsed().as_secs() > 8 {
            break;
        }
        if !e.file_type().is_file() || gate.is_sensitive(e.path()) {
            continue;
        }
        if e.metadata()
            .map(|m| m.len() > GREP_MAX_FILE)
            .unwrap_or(true)
        {
            continue;
        }
        files += 1;
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let rel = e
            .path()
            .strip_prefix(root)
            .unwrap_or(e.path())
            .to_string_lossy()
            .replace('\\', "/");
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                out.push(json!({"path": rel, "line": i + 1, "text": crate::redact::redact(&clip(line.trim_end(), 300))}));
                if out.len() >= limit {
                    break;
                }
            }
        }
    }
    out
}

fn deliver_of(s: &str) -> crate::heartbeat::Deliver {
    let t = s.trim();
    if t.eq_ignore_ascii_case("silent") {
        crate::heartbeat::Deliver::Silent
    } else if t.is_empty() {
        crate::heartbeat::Deliver::Default
    } else {
        crate::heartbeat::Deliver::Target(t.to_string())
    }
}

fn msg_json(i: usize, m: &crate::types::Message) -> Value {
    let mut v = serde_json::to_value(m).unwrap_or(json!({}));
    v["index"] = json!(i);
    // Bound what one page can carry: long text blocks are clipped.
    if let Some(blocks) = v["content"].as_array_mut() {
        for b in blocks {
            if let Some(t) = b["text"].as_str() {
                if t.chars().count() > MAX_TEXT {
                    b["text"] = json!(clip(t, MAX_TEXT));
                    b["truncated"] = json!(true);
                }
            }
        }
    }
    v
}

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
        // ------------------------------------------------------------------ cron
        ("GET", "/api/crons") => {
            let jobs = gw.cron.list().unwrap_or_default();
            Response::json(
                200,
                &json!({
                    "jobs": jobs.iter().map(job_json).collect::<Vec<_>>(),
                    "default_tz": "local",
                }),
            )
        }
        ("POST", "/api/crons") => create_cron(gw, req, claims),
        ("GET", "/api/crons/{id}") => match gw.cron.get(&id) {
            Ok(Some(j)) => Response::json(200, &job_json(&j)),
            _ => Response::error(404, "not_found", "no such job"),
        },
        ("PATCH", "/api/crons/{id}") => patch_cron(gw, req, &id),
        ("DELETE", "/api/crons/{id}") => match gw.cron.remove(&id) {
            Ok(true) => Response::json(200, &json!({"ok": true})),
            Ok(false) => Response::error(404, "not_found", "no such job"),
            Err(e) => internal(e),
        },
        ("POST", "/api/crons/{id}/enable") => {
            let enabled = match super::dash_ext::parse_json_object(req) {
                Ok(b) => b.get("enabled").and_then(|e| e.as_bool()).unwrap_or(true),
                Err(r) => return Some(r),
            };
            match gw.cron.set_enabled(&id, enabled) {
                Ok(true) => Response::json(200, &json!({"ok": true, "enabled": enabled})),
                Ok(false) => Response::error(404, "not_found", "no such job"),
                Err(e) => internal(e),
            }
        }
        ("POST", "/api/crons/{id}/run") => run_cron(gw, req, &id).await,
        ("GET", "/api/crons/{id}/history") => {
            let limit = match q_int(req, "limit", 30, 1, 500) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            match gw.cron.get(&id) {
                Ok(Some(j)) => match gw.cron.history(Some(&j.id), limit) {
                    Ok(h) => Response::json(200, &json!({"job": j.id, "history": h})),
                    Err(e) => internal(e),
                },
                _ => Response::error(404, "not_found", "no such job"),
            }
        }

        // ------------------------------------------------------------------ lessons
        ("GET", "/api/lessons") => {
            let limit = match q_int(req, "limit", LESSON_LIST_LIMIT, 1, LESSON_LIST_LIMIT_MAX) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            let offset = match q_int(req, "offset", 0, 0, LESSON_LIST_OFFSET_MAX) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            match gw.engine.lessons().list() {
                Ok(mut all) => {
                    all.reverse(); // newest first
                    let total = all.len();
                    let page: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
                    let returned = page.len();
                    Response::json(
                        200,
                        &json!({
                            "lessons": page, "total": total, "limit": limit, "offset": offset,
                            "returned": returned,
                            "omitted": total.saturating_sub(offset + returned),
                        }),
                    )
                }
                Err(e) => internal(e),
            }
        }
        ("POST", "/api/lessons") => {
            let b = match req.json() {
                Ok(b) => b,
                Err(e) => return Some(bad(&e.to_string())),
            };
            let Some(text) = b["text"].as_str().map(str::trim).filter(|t| !t.is_empty()) else {
                return Some(bad("`text` is required"));
            };
            let scope = b["repo_scope"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from);
            match gw.engine.lessons().add(&crate::redact::redact(text), scope) {
                Ok(l) => Response::json(201, &serde_json::to_value(&l).unwrap_or(json!({}))),
                Err(e) => bad(&format!("{e:#}")),
            }
        }
        ("DELETE", "/api/lessons/{id}") => match gw.engine.lessons().remove(&id) {
            Ok(true) => Response::json(200, &json!({"ok": true})),
            Ok(false) => Response::error(404, "not_found", "no such lesson"),
            Err(e) => internal(e),
        },

        // ------------------------------------------------------------------ knowledge
        ("GET", "/api/knowledge/sources") => {
            let lib = match crate::knowledge::Library::open_at(&gw.dash.paths().knowledge_db) {
                Ok(l) => l,
                Err(e) => return Some(internal(e)),
            };
            let sources = match lib.store.list_sources() {
                Ok(s) => s,
                Err(e) => return Some(internal(e)),
            };
            let v: Vec<Value> = sources
                .iter()
                .map(|s| json!({"id": s.id, "kind": s.kind, "uri": s.uri, "title": s.title, "items": s.items, "chunks": s.chunks, "added_at": s.added_at, "synced_at": s.synced_at}))
                .collect();
            let stats = lib
                .store
                .stats()
                .ok()
                .and_then(|s| serde_json::to_value(s).ok());
            Response::json(200, &json!({"sources": v, "stats": stats}))
        }
        ("GET", "/api/knowledge/items") => {
            let Some(sid) = req.query.get("source").and_then(|s| s.parse::<i64>().ok()) else {
                return Some(bad("`source` (integer source id) is required"));
            };
            let limit = match q_int(req, "limit", 200, 1, 2000) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            let lib = match crate::knowledge::Library::open_at(&gw.dash.paths().knowledge_db) {
                Ok(l) => l,
                Err(e) => return Some(internal(e)),
            };
            match lib.store.source(sid) {
                Ok(Some(_)) => {}
                _ => return Some(Response::error(404, "not_found", "no such source")),
            }
            match lib.store.item_labels(sid) {
                Ok(l) => {
                    let total = l.len();
                    Response::json(
                        200,
                        &json!({"source": sid, "items": l.into_iter().take(limit).collect::<Vec<_>>(), "total": total}),
                    )
                }
                Err(e) => internal(e),
            }
        }
        ("GET", "/api/knowledge/search") => {
            let Some(q) = req
                .query
                .get("q")
                .map(|q| q.trim())
                .filter(|q| !q.is_empty())
            else {
                return Some(bad("`q` is required"));
            };
            let limit = match q_int(req, "limit", 8, 1, 50) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            let lib = match crate::knowledge::Library::open_at(&gw.dash.paths().knowledge_db) {
                Ok(l) => l,
                Err(e) => return Some(internal(e)),
            };
            match lib.search(q, limit).await {
                Ok(o) => {
                    let hits: Vec<Value> = o
                        .hits
                        .iter()
                        .map(|h| {
                            json!({
                                "text": crate::redact::redact(&clip(&h.row.text, 1200)),
                                "label": h.row.item_label, "title": h.row.item_title,
                                "source_id": h.row.source_id, "source_kind": h.row.source_kind,
                                "source_uri": h.row.source_uri, "score": h.score, "legs": h.legs,
                                "citation": crate::knowledge::citation(&h.row),
                            })
                        })
                        .collect();
                    Response::json(
                        200,
                        &json!({"hits": hits, "vector_used": o.vector_used, "graph_used": o.graph_used, "note": o.vector_note}),
                    )
                }
                Err(e) => internal(e),
            }
        }

        // ------------------------------------------------------------------ heartbeat
        ("GET", "/api/heartbeat/tasks") => {
            let path = gw.dash.paths().heartbeat;
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let (tasks, warnings) = crate::heartbeat::parse_tasks(&text);
            let v: Vec<Value> = tasks
                .iter()
                .map(|t| {
                    json!({"line": t.line, "text": t.text, "deliver": match &t.deliver {
                        crate::heartbeat::Deliver::Default => Value::Null,
                        crate::heartbeat::Deliver::Silent => json!("silent"),
                        crate::heartbeat::Deliver::Target(s) => json!(s),
                    }})
                })
                .collect();
            Response::json(200, &json!({"tasks": v, "warnings": warnings}))
        }
        ("POST", "/api/heartbeat/tasks") => {
            let b = match req.json() {
                Ok(b) => b,
                Err(e) => return Some(bad(&e.to_string())),
            };
            let Some(text) = b["text"].as_str().filter(|t| !t.trim().is_empty()) else {
                return Some(bad("`text` is required"));
            };
            let d = deliver_of(b["deliver"].as_str().unwrap_or(""));
            match crate::heartbeat::append_task(&gw.dash.paths().heartbeat, text, &d) {
                Ok(()) => Response::json(201, &json!({"ok": true})),
                Err(e) => bad(&format!("{e:#}")),
            }
        }

        // ------------------------------------------------------------------ files
        ("GET", "/api/file-search") => {
            let root = match resolve_root(gw, req) {
                Ok(r) => r,
                Err(r) => return Some(r),
            };
            let q = req.query.get("q").cloned().unwrap_or_default();
            let kinds = crate::filesearch::Kinds::parse(
                req.query.get("kinds").map(|s| s.as_str()).unwrap_or(""),
            );
            let limit = match q_int(
                req,
                "limit",
                crate::filesearch::DEFAULT_LIMIT as i64,
                1,
                crate::filesearch::LIMIT_CEILING as i64,
            ) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            let hits = tokio::task::spawn_blocking(move || {
                crate::filesearch::search(&root, &q, kinds, limit)
            })
            .await
            .unwrap_or_default();
            let v: Vec<Value> = hits
                .iter()
                .map(|h| json!({"path": h.path, "name": h.name, "is_dir": h.is_dir, "score": h.score}))
                .collect();
            Response::json(200, &json!({"results": v}))
        }
        ("GET", "/api/path-complete") => {
            let root = match resolve_root(gw, req) {
                Ok(r) => r,
                Err(r) => return Some(r),
            };
            // `prefix` is what the user typed: everything up to the last `/` is the directory,
            // the rest is the name prefix to complete.
            let prefix = req.query.get("prefix").cloned().unwrap_or_default();
            let (dir, q) = match prefix.rfind('/') {
                Some(i) => (prefix[..=i].to_string(), prefix[i + 1..].to_string()),
                None => (String::new(), prefix.clone()),
            };
            let r = crate::filesearch::path_complete(&root, &dir, &q);
            if r.outside {
                return Some(Response::error(
                    403,
                    "forbidden",
                    "prefix must stay inside the working directory",
                ));
            }
            let v: Vec<Value> = r
                .results
                .iter()
                .map(|e| json!({"path": e.path, "name": e.name, "kind": e.kind, "size": e.size, "mtime": e.mtime}))
                .collect();
            Response::json(200, &json!({"results": v}))
        }
        ("GET", "/api/file-grep") => {
            let root = match resolve_root(gw, req) {
                Ok(r) => r,
                Err(r) => return Some(r),
            };
            let Some(pat) = req.query.get("pattern").filter(|p| !p.is_empty()) else {
                return Some(bad("`pattern` is required"));
            };
            let limit = match q_int(req, "limit", 100, 1, 500) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            let start = match contained(
                &root,
                req.query.get("path").map(|s| s.as_str()).unwrap_or(""),
            ) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let ci = req
                .query
                .get("ignore_case")
                .is_some_and(|v| v == "1" || v == "true");
            let re = match regex::RegexBuilder::new(pat)
                .case_insensitive(ci)
                .size_limit(1 << 20)
                .build()
            {
                Ok(r) => r,
                Err(e) => return Some(coded(400, "invalid_pattern", &e.to_string())),
            };
            let matches = tokio::task::spawn_blocking(move || grep_tree(&root, &start, &re, limit))
                .await
                .unwrap_or_default();
            Response::json(
                200,
                &json!({"matches": matches, "truncated": matches.len() >= limit}),
            )
        }

        // ------------------------------------------------------------------ sessions
        ("GET", "/api/sessions/search") => {
            let Some(q) = req
                .query
                .get("q")
                .map(|q| q.trim())
                .filter(|q| !q.is_empty())
            else {
                return Some(bad("`q` is required"));
            };
            let limit = match q_int(req, "limit", 20, 1, 100) {
                Ok(n) => n as usize,
                Err(r) => return Some(r),
            };
            let query = crate::session_search::Query {
                terms: crate::session_search::parse_terms(q),
                agent: req.query.get("agent").filter(|s| !s.is_empty()).cloned(),
                cwd: req.query.get("cwd").filter(|s| !s.is_empty()).cloned(),
                limit,
                ..Default::default()
            };
            match crate::session_search::search(gw.engine.sessions(), &query) {
                Ok(hits) => {
                    let v: Vec<Value> = hits
                        .iter()
                        .take(limit)
                        .map(|h| json!({"id": h.meta.id, "title": h.meta.title, "agent": h.meta.agent, "cwd": h.meta.cwd, "updated": h.meta.updated, "score": h.score, "matches": h.matches, "snippet": crate::redact::redact(&h.snippet)}))
                        .collect();
                    Response::json(200, &json!({"results": v}))
                }
                Err(e) => internal(e),
            }
        }
        ("GET", "/api/sessions/{id}/messages") => {
            if !valid_id(&id) || gw.engine.sessions().meta(&id).is_err() {
                return Some(Response::error(404, "not_found", "no such session"));
            }
            let msgs = gw.engine.sessions().load(&id).unwrap_or_default();
            let total = msgs.len() as i64;
            let limit = match q_int(req, "limit", MESSAGES_LIMIT, 1, MESSAGES_LIMIT_MAX) {
                Ok(n) => n,
                Err(r) => return Some(r),
            };
            let before = match q_int(req, "before", total, 0, total) {
                Ok(n) => n,
                Err(r) => return Some(r),
            };
            let start = (before - limit).max(0);
            let page: Vec<Value> = (start..before)
                .map(|i| msg_json(i as usize, &msgs[i as usize]))
                .collect();
            Response::json(
                200,
                &json!({"messages": page, "total": total, "start": start, "end": before, "has_more": start > 0}),
            )
        }
        ("POST", "/api/sessions/{id}/steer") | ("POST", "/api/sessions/{id}/queue") => {
            if !valid_id(&id) || gw.engine.sessions().meta(&id).is_err() {
                return Some(Response::error(404, "not_found", "no such session"));
            }
            let b = match req.json() {
                Ok(b) => b,
                Err(e) => return Some(bad(&e.to_string())),
            };
            let Some(text) = b["text"].as_str().filter(|t| !t.trim().is_empty()) else {
                return Some(bad("`text` is required"));
            };
            let mode = if pattern.ends_with("/steer") {
                crate::lifecycle::SendMode::Steer
            } else {
                crate::lifecycle::SendMode::Queue
            };
            match crate::lifecycle::global().send(
                &id,
                &crate::redact::redact(text),
                mode,
                Some("http"),
            ) {
                Ok(crate::lifecycle::SendOutcome::Steered) => {
                    Response::json(200, &json!({"ok": true, "outcome": "steered"}))
                }
                Ok(crate::lifecycle::SendOutcome::Queued(n)) => Response::json(
                    200,
                    &json!({"ok": true, "outcome": "queued", "position": n}),
                ),
                Ok(crate::lifecycle::SendOutcome::Idle) => coded(
                    409,
                    "idle",
                    "no turn is running in this session; send a normal turn instead",
                ),
                Err(e) => coded(409, "queue_full", &e),
            }
        }

        // ------------------------------------------------------------------ side questions
        ("GET", "/api/sessions/{id}/side") => {
            let st = gw.dash.side.lock().unwrap();
            match st.get(&id) {
                Some(s) => {
                    Response::json(200, &json!({"open": true, "busy": s.busy, "asks": s.asks}))
                }
                None => Response::json(200, &json!({"open": false, "busy": false, "asks": 0})),
            }
        }
        ("POST", "/api/sessions/{id}/side") => side_ask(gw, req, &id).await,
        ("POST", "/api/sessions/{id}/side/stop") => {
            let st = gw.dash.side.lock().unwrap();
            match st.get(&id) {
                Some(s) if s.busy => {
                    s.cancel.cancel();
                    Response::json(200, &json!({"stopped": true}))
                }
                _ => Response::json(200, &json!({"stopped": false})),
            }
        }
        ("POST", "/api/sessions/{id}/side/close") => {
            let removed = gw.dash.side.lock().unwrap().remove(&id);
            if let Some(s) = &removed {
                s.cancel.cancel();
            }
            Response::json(200, &json!({"closed": removed.is_some()}))
        }

        // ------------------------------------------------------------------ runs
        ("POST", "/api/runs") => spawn_run(gw, req),
        ("GET", "/api/runs/{id}") => match crate::runs::registry().get(&id) {
            Some(r) => Response::json(200, &crate::gwctl::runs_json(&[r])[0].clone()),
            None => Response::error(404, "not_found", "no such run"),
        },
        ("POST", "/api/runs/{id}/steer") => {
            let b = match req.json() {
                Ok(b) => b,
                Err(e) => return Some(bad(&e.to_string())),
            };
            let Some(text) = b["text"].as_str().filter(|t| !t.trim().is_empty()) else {
                return Some(bad("`text` is required"));
            };
            let mode = match b["mode"].as_str() {
                Some("queue") => crate::lifecycle::SendMode::Queue,
                _ => crate::lifecycle::SendMode::Steer,
            };
            let Some(run) = crate::runs::registry().get(&id) else {
                return Some(Response::error(404, "not_found", "no such run"));
            };
            match crate::runs::run_steer(&run, text, mode, Some("http")) {
                Ok(msg) => Response::json(200, &json!({"ok": true, "message": msg})),
                Err(e) => coded(409, "conflict", &e),
            }
        }

        // ------------------------------------------------------------------ notify / usage / status / config
        ("GET", "/api/notify") => {
            let n = crate::notify::Notifier::new(gw.dash.paths().notify);
            let unread = req
                .query
                .get("unread")
                .is_some_and(|v| v == "1" || v == "true");
            match n.list(unread) {
                Ok(l) => {
                    let unread_n = l.iter().filter(|x| !x.acked).count();
                    Response::json(200, &json!({"notes": l, "unread": unread_n}))
                }
                Err(e) => internal(e),
            }
        }
        ("POST", "/api/notify/ack") => {
            let b = match req.json() {
                Ok(b) => b,
                Err(e) => return Some(bad(&e.to_string())),
            };
            let n = crate::notify::Notifier::new(gw.dash.paths().notify);
            let acked = b["acked"].as_bool().unwrap_or(true);
            match n.set_acked(b["id"].as_str().filter(|s| !s.is_empty()), acked) {
                Ok(c) => Response::json(200, &json!({"ok": true, "changed": c})),
                Err(e) => internal(e),
            }
        }
        ("POST", "/api/notify/dismiss") => {
            let b = match req.json() {
                Ok(b) => b,
                Err(e) => return Some(bad(&e.to_string())),
            };
            let (Some(source), Some(key)) = (b["source"].as_str(), b["key"].as_str()) else {
                return Some(bad("source and key are required"));
            };
            let n = crate::notify::Notifier::new(gw.dash.paths().notify);
            match n.dismiss_key(source, key) {
                Ok(removed) => {
                    if removed {
                        gw.broker.publish(
                            json!({"type": "notification_dismiss", "source": source, "key": key}),
                        );
                    }
                    Response::json(200, &json!({"ok": true, "removed": removed}))
                }
                Err(e) => internal(e),
            }
        }
        ("GET", "/api/usage") => {
            use crate::usage::{aggregate_with, GroupBy, UsageStore};
            let by = match req.query.get("by").map(|s| s.as_str()).unwrap_or("day") {
                "session" => GroupBy::Session,
                "model" => GroupBy::Model,
                "agent" => GroupBy::Agent,
                "channel" => GroupBy::Channel,
                "day" => GroupBy::Day,
                _ => return Some(bad("`by` must be day, session, model, agent or channel")),
            };
            let days = match q_int(req, "days", 30, 1, 3650) {
                Ok(n) => n,
                Err(r) => return Some(r),
            };
            let store = UsageStore::beside_sessions(gw.engine.sessions().root());
            let records = match req.query.get("session").filter(|s| !s.is_empty()) {
                Some(s) if valid_id(s) => store.load_session(s),
                Some(_) => return Some(bad("invalid session id")),
                None => store.load_all(),
            };
            match records {
                Ok(r) => {
                    let since = chrono::Utc::now() - chrono::Duration::days(days);
                    let sessions = gw.engine.sessions();
                    let chan = |sid: &str| {
                        sessions
                            .meta(sid)
                            .map(|m| crate::usage::channel_from_title(&m.title))
                            .unwrap_or_else(|_| "cli".into())
                    };
                    let (total, groups) = aggregate_with(&r, by, Some(since), &chan);
                    Response::json(
                        200,
                        &json!({"days": days, "total": total, "groups": groups}),
                    )
                }
                Err(e) => internal(e),
            }
        }
        ("GET", "/api/status") => {
            let sessions = gw.engine.sessions().list().unwrap_or_default();
            let jobs = gw.cron.list().unwrap_or_default();
            let unread = crate::notify::Notifier::new(gw.dash.paths().notify)
                .unread()
                .unwrap_or(0);
            let (active, total_runs) = crate::runs::registry().counts();
            Response::json(
                200,
                &json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "backend": gw.engine.config().backend,
                    "sessions": {"total": sessions.len(), "running": gw.active_sessions().len()},
                    "runs": {"active": active, "total": total_runs},
                    "cron": {"jobs": jobs.len(), "enabled": jobs.iter().filter(|j| j.enabled).count()},
                    "pending_approvals": gw.broker.list().len(),
                    "notifications_unread": unread,
                }),
            )
        }
        ("GET", "/api/summary") => {
            let jobs = gw.cron.list().unwrap_or_default();
            let lessons = gw.engine.lessons().list().unwrap_or_default();
            Response::json(
                200,
                &json!({
                    "cron": crate::cmdbar::cron_summary_json(&jobs, chrono::Utc::now()),
                    "lessons": crate::cmdbar::lessons_summary_json(&lessons),
                }),
            )
        }
        ("GET", "/api/config") => {
            let mut v = serde_json::to_value(gw.engine.config()).unwrap_or(json!({}));
            // MCP server entries can carry env secrets and headers: names only.
            let names: Vec<String> = gw.engine.config().mcp_servers.keys().cloned().collect();
            v["mcp_servers"] = json!(names);
            Response::json(200, &v)
        }
        _ => {
            if let Some(r) = super::dash_app::dispatch(gw, req, m, pattern, caps, claims).await {
                return Some(r);
            }
            return super::dash_ext::dispatch(gw, req, m, pattern, caps).await;
        }
    })
}

fn create_cron(gw: &Gateway, req: &Request, claims: &Option<Claims>) -> Response {
    let b = match req.json() {
        Ok(b) => b,
        Err(e) => return bad(&e.to_string()),
    };
    let sched = match str_field(&b, "schedule") {
        Ok(Some(s)) if !s.trim().is_empty() => s.to_string(),
        Ok(_) => return coded(400, "invalid_cron", "`schedule` is required"),
        Err(r) => return r,
    };
    let warning = match check_schedule(&sched) {
        Ok(w) => w,
        Err(r) => return r,
    };
    let (prompt, agent, tz, command, cwd) = match (
        str_field(&b, "prompt"),
        str_field(&b, "agent"),
        str_field(&b, "timezone"),
        str_field(&b, "command"),
        str_field(&b, "cwd"),
    ) {
        (Ok(p), Ok(a), Ok(t), Ok(c), Ok(w)) => (p, a, t, c, w),
        (Err(r), ..)
        | (_, Err(r), ..)
        | (_, _, Err(r), ..)
        | (_, _, _, Err(r), _)
        | (_, _, _, _, Err(r)) => return r,
    };
    // A shell command bypasses the approval gate, so only the master (API) credential may set one.
    if command.is_some_and(|c| !c.trim().is_empty()) && !matches!(claims, Some(Claims::Master)) {
        return coded(
            403,
            "owner_only",
            "shell-command jobs can only be created with the master API token",
        );
    }
    let cwd = match cwd.filter(|c| !c.is_empty()) {
        None => gw.cwd.clone(),
        Some(p) => match PathBuf::from(p).canonicalize() {
            Ok(c) if c.is_dir() && c.starts_with(&gw.cwd) => c,
            _ => return bad("cwd must be an existing directory inside the gateway's working root"),
        },
    };
    let (sd, ap, to) = match (
        skip_dates(&b),
        u64_field(&b, "auto_pause_after_failures"),
        u64_field(&b, "timeout_secs"),
    ) {
        (Ok(s), Ok(a), Ok(t)) => (s, a, t),
        (Err(r), ..) | (_, Err(r), _) | (_, _, Err(r)) => return r,
    };
    let new = NewJob {
        schedule: sched,
        agent: agent.filter(|a| !a.is_empty()).map(String::from),
        prompt: prompt.unwrap_or_default().to_string(),
        command: command.filter(|c| !c.trim().is_empty()).map(String::from),
        cwd: Some(cwd),
        timezone: tz.filter(|t| !t.is_empty()).map(String::from),
        skip_dates: sd.unwrap_or_default(),
        auto_pause_after_failures: ap.map(|n| n as u32),
        timeout_secs: to,
        ..Default::default()
    };
    let folder = match str_field(&b, "folder_id") {
        Ok(Some(f)) if !f.is_empty() => {
            if !super::dash_ext::folder_exists(gw, f) {
                return coded(400, "unknown_folder", "no such cron folder");
            }
            Some(f.to_string())
        }
        Ok(_) => None,
        Err(r) => return r,
    };
    match gw.cron.add(new).and_then(|j| match folder {
        Some(f) => gw.cron.update_job(
            &j.id,
            JobPatch {
                folder_id: Some(f),
                ..Default::default()
            },
        ),
        None => Ok(j),
    }) {
        Ok(j) => {
            let mut v = job_json(&j);
            if let Some(w) = warning {
                v["warnings"] = json!([w]);
            }
            Response::json(201, &v)
        }
        Err(e) => coded(400, "invalid_job", &format!("{e:#}")),
    }
}

fn patch_cron(gw: &Gateway, req: &Request, id: &str) -> Response {
    let b = match super::dash_ext::parse_json_object(req) {
        Ok(m) => Value::Object(m),
        Err(r) => return r,
    };
    let mut warnings: Vec<String> = vec![];
    if b.get("enabled").is_some() {
        warnings.push("`enabled` is ignored here; use POST /api/crons/{id}/enable".into());
    }
    let mut p = JobPatch::default();
    match str_field(&b, "schedule") {
        Ok(Some(s)) if s.trim().is_empty() => {
            warnings.push("an empty `schedule` leaves the schedule unchanged".into())
        }
        Ok(Some(s)) => match check_schedule(s) {
            Ok(w) => {
                warnings.extend(w);
                p.schedule = Some(s.to_string());
            }
            Err(r) => return r,
        },
        Ok(None) => {}
        Err(r) => return r,
    }
    match str_field(&b, "timezone") {
        Ok(t) => p.timezone = t.map(String::from),
        Err(r) => return r,
    }
    match str_field(&b, "prompt") {
        Ok(t) => p.prompt = t.map(String::from),
        Err(r) => return r,
    }
    match skip_dates(&b) {
        Ok(s) => p.skip_dates = s,
        Err(r) => return r,
    }
    match u64_field(&b, "auto_pause_after_failures") {
        Ok(n) => p.auto_pause_after_failures = n.map(|n| n as u32),
        Err(r) => return r,
    }
    match u64_field(&b, "timeout_secs") {
        Ok(n) => p.timeout_secs = n,
        Err(r) => return r,
    }
    match str_field(&b, "folder_id") {
        Ok(Some(f)) if !f.is_empty() && !super::dash_ext::folder_exists(gw, f) => {
            return coded(400, "unknown_folder", "no such cron folder");
        }
        Ok(f) => p.folder_id = f.map(String::from),
        Err(r) => return r,
    }
    let nothing = p.schedule.is_none()
        && p.folder_id.is_none()
        && p.timezone.is_none()
        && p.skip_dates.is_none()
        && p.auto_pause_after_failures.is_none()
        && p.timeout_secs.is_none()
        && p.prompt.is_none();
    if nothing && warnings.iter().all(|w| !w.contains("empty `schedule`")) {
        return coded(400, "no_fields", "no fields to update");
    }
    if nothing {
        return match gw.cron.get(id) {
            Ok(Some(j)) => Response::json(200, &json!({"job": job_json(&j), "warnings": warnings})),
            _ => Response::error(404, "not_found", "no such job"),
        };
    }
    match gw.cron.update_job(id, p) {
        Ok(j) => Response::json(200, &json!({"job": job_json(&j), "warnings": warnings})),
        Err(e) if format!("{e}").contains("no such job") => {
            Response::error(404, "not_found", "no such job")
        }
        Err(e) => coded(400, "invalid_job", &format!("{e:#}")),
    }
}

async fn run_cron(gw: &Arc<Gateway>, req: &Request, id: &str) -> Response {
    let job = match gw.cron.get(id) {
        Ok(Some(j)) => j,
        _ => return Response::error(404, "not_found", "no such job"),
    };
    let wait = req
        .json()
        .ok()
        .map(|b| b["wait"] == json!(true))
        .unwrap_or(false)
        || req.query.get("wait").is_some_and(|v| v == "1");
    let runner: Arc<dyn crate::cron::AgentRunner> = Arc::new(crate::cli::EngineRunner {
        engine: gw.engine.clone(),
        cwd: gw.cwd.clone(),
    });
    let store = gw.cron.clone();
    let jid = job.id.clone();
    if wait {
        return match store.run_now(&jid, &runner).await {
            Ok(r) => Response::json(
                200,
                &json!({"job": r.job_id, "ok": r.ok, "output": crate::redact::redact(&clip(&r.output, 8000))}),
            ),
            Err(e) => coded(409, "run_failed", &format!("{e:#}")),
        };
    }
    tokio::spawn(async move {
        let _ = store.run_now(&jid, &runner).await;
    });
    Response::json(202, &json!({"started": true, "job": job.id}))
}

fn spawn_run(gw: &Arc<Gateway>, req: &Request) -> Response {
    let b = match req.json() {
        Ok(b) => b,
        Err(e) => return bad(&e.to_string()),
    };
    let Some(task) = b["task"]
        .as_str()
        .or_else(|| b["prompt"].as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return bad("`task` is required");
    };
    let agent = b["agent"]
        .as_str()
        .filter(|a| !a.is_empty())
        .unwrap_or("dev-team");
    let cwd = match b["cwd"].as_str().filter(|c| !c.is_empty()) {
        None => gw.cwd.clone(),
        Some(p) => match PathBuf::from(p).canonicalize() {
            Ok(c) if c.is_dir() && c.starts_with(&gw.cwd) => c,
            _ => return bad("cwd must be an existing directory inside the gateway's working root"),
        },
    };
    if gw.engine.load_agent(&cwd, agent).is_err() {
        return coded(400, "unknown_agent", &format!("no such agent: {agent}"));
    }
    let id = crate::runs::spawn_background(&gw.engine, agent, task, cwd, None, 1);
    // Completion shows up on the event stream (`GET /api/events`) as a `run_done` frame.
    let broker = gw.broker.clone();
    let rid = id.clone();
    tokio::spawn(async move {
        if let Some(r) = crate::runs::registry()
            .wait(&rid, std::time::Duration::from_secs(24 * 3600))
            .await
        {
            if r.state.is_terminal() {
                broker.publish(json!({
                    "type": "run_done", "id": rid, "state": r.state.as_str(),
                    "result": r.result.as_deref().map(|t| crate::redact::redact(&clip(t, 2000))),
                    "error": r.error,
                }));
            }
        }
    });
    Response::json(202, &json!({"id": id, "state": "queued"}))
}

async fn side_ask(gw: &Arc<Gateway>, req: &Request, id: &str) -> Response {
    if !valid_id(id) || gw.engine.sessions().meta(id).is_err() {
        return Response::error(404, "not_found", "no such session");
    }
    let b = match req.json() {
        Ok(b) => b,
        Err(e) => return bad(&e.to_string()),
    };
    let q = b["question"]
        .as_str()
        .or_else(|| b["text"].as_str())
        .unwrap_or("")
        .to_string();
    if let Err(e) = crate::side::validate_question(&q) {
        return coded(400, "invalid_question", &format!("{e:#}"));
    }
    let cancel = CancelToken::new();
    {
        let mut st = gw.dash.side.lock().unwrap();
        let e = st.entry(id.to_string()).or_insert_with(|| SideEntry {
            cancel: CancelToken::new(),
            asks: 0,
            busy: false,
        });
        if e.busy {
            return coded(409, "busy", "a side question is already being answered");
        }
        e.busy = true;
        e.asks += 1;
        e.cancel = cancel.clone();
    }
    let g = gw.clone();
    let sid = id.to_string();
    let run = async move {
        let r = tokio::select! {
            r = crate::side::ask(&g.engine, &sid, &q) => Some(r),
            _ = cancel.cancelled() => None,
        };
        if let Some(e) = g.dash.side.lock().unwrap().get_mut(&sid) {
            e.busy = false;
        }
        r
    };
    let result_json = |r: Option<anyhow::Result<String>>| match r {
        Some(Ok(t)) => (
            200,
            "side_result",
            json!({"text": crate::redact::redact(&t)}),
        ),
        Some(Err(e)) => (500, "error", json!({"message": format!("{e:#}")})),
        None => (200, "side_stopped", json!({"text": ""})),
    };
    if !(req.wants_sse() || b["stream"] == json!(true)) {
        let (st, k, v) = result_json(run.await);
        return match k {
            "side_result" => Response::json(st, &json!({"answer": v["text"]})),
            "side_stopped" => Response::json(200, &json!({"stopped": true})),
            _ => Response::json(
                st,
                &json!({"error": {"code": "internal", "message": v["message"]}}),
            ),
        };
    }
    let (tx, rx) = mpsc::channel::<String>(8);
    tokio::spawn(async move {
        let _ = tx
            .send(sse_frame("side_open", &json!({"session": ""})))
            .await;
        let (_, k, v) = result_json(run.await);
        let _ = tx.send(sse_frame(k, &v)).await;
        let _ = tx.send(sse_frame("done", &json!({}))).await;
    });
    Response::sse(rx)
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn contained_refuses_escape() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("a")).unwrap();
        assert!(contained(&root, "a").is_ok());
        assert!(contained(&root, "../").is_err());
        assert!(contained(&root, "/etc").is_err());
        assert_eq!(contained(&root, "").ok().unwrap(), root);
    }

    #[test]
    fn grep_finds_lines_and_skips_sensitive() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "hello\nTODO: x\nworld\n").unwrap();
        std::fs::write(root.join(".env"), "TODO=secret\n").unwrap();
        std::fs::create_dir(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules/x.txt"), "TODO\n").unwrap();
        let re = regex::Regex::new("TODO").unwrap();
        let m = grep_tree(&root, &root, &re, 10);
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0]["path"], "a.txt");
        assert_eq!(m[0]["line"], 2);
    }
}
