//! More dashboard routes: cron ack and folders, the memory layer documents and settings,
//! whole-install portability (export / preview / import), proactive `send-message` and live
//! `system` metrics. Every route sits behind the gateway's token check like the rest of
//! `dash_api`.
use super::http::{Request, Response};
use super::Gateway;
use crate::delivery::{Post, Route, Router};
use crate::notify::Priority;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_DOC_BYTES: usize = 512 * 1024;
const MAX_MESSAGE_CHARS: usize = 20_000;
const MAX_FOLDERS: usize = 200;
const MAX_FOLDER_NAME: usize = 80;
const PREVIEW_LISTED: usize = 200;

/// State this module keeps on the gateway (see `DashState`).
#[derive(Default)]
pub struct ExtState {
    pub home: Mutex<Option<PathBuf>>,
    pub router: Mutex<Option<Arc<Router>>>,
    folders_lock: Mutex<()>,
}

impl ExtState {
    pub fn home(&self) -> PathBuf {
        self.home
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(crate::paths::home)
    }
    fn router(&self) -> Arc<Router> {
        self.router
            .lock()
            .unwrap()
            .get_or_insert_with(|| Arc::new(Router::real()))
            .clone()
    }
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

/// Parse a JSON request body that must be a top-level object. An absent body is an empty object
/// (routes decide whether that is acceptable); unparseable JSON is 400 `invalid_json` and any
/// other top-level value (list, string, number, `null`) is 400 `body_not_object`.
pub fn parse_json_object(req: &Request) -> Result<Map<String, Value>, Response> {
    if req.body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(&req.body) {
        Err(e) => Err(coded(
            400,
            "invalid_json",
            &format!("invalid JSON body: {e}"),
        )),
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(coded(
            400,
            "body_not_object",
            "the request body must be a JSON object",
        )),
    }
}

pub(super) async fn dispatch(
    gw: &Arc<Gateway>,
    req: &Request,
    m: &str,
    pattern: &str,
    caps: &[String],
) -> Option<Response> {
    let id = caps.first().cloned().unwrap_or_default();
    Some(match (m, pattern) {
        ("POST", "/api/crons/{id}/ack") => cron_ack(gw, req, &id),
        ("GET", "/api/cron-folders") => match load_folders(&gw.dash.ext.home()) {
            Ok(f) => Response::json(200, &json!({"folders": f})),
            Err(e) => internal(e),
        },
        ("POST", "/api/cron-folders") => folder_create(gw, req),
        ("PATCH", "/api/cron-folders/{id}") => folder_rename(gw, req, &id),
        ("DELETE", "/api/cron-folders/{id}") => folder_delete(gw, &id),

        ("GET", "/api/memory/preferences") => doc_get(gw, "preferences.md"),
        ("PUT", "/api/memory/preferences") => doc_put(gw, req, "preferences.md"),
        ("GET", "/api/memory/projects") => doc_get(gw, "projects.md"),
        ("PUT", "/api/memory/projects") => doc_put(gw, req, "projects.md"),
        ("GET", "/api/memory/history") => history_get(gw, req),
        ("PUT", "/api/memory/history") => history_put(gw, req),
        ("GET", "/api/memory/settings") => Response::json(200, &settings_json(&gw.dash.ext.home())),
        ("PUT", "/api/memory/settings") => settings_put(gw, req),

        ("GET", "/api/portability/export") => export(gw).await,
        ("POST", "/api/portability/preview") => preview(gw, req).await,
        ("POST", "/api/portability/import") => import(gw, req).await,

        ("POST", "/api/send-message") => send_message(gw, req).await,
        ("GET", "/api/system") => Response::json(200, &system_json(gw)),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// cron ack and folders

fn cron_ack(gw: &Gateway, req: &Request, id: &str) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let acked = match b.get("acked") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(v)) => *v,
        Some(_) => return coded(400, "invalid_acked", "`acked` must be a boolean"),
    };
    match gw.cron.set_acked(id, acked) {
        Ok(true) => Response::json(200, &json!({"ok": true, "acked": acked})),
        // Nothing saved: the caller must not show "Acknowledged".
        Ok(false) => Response::json(200, &json!({"ok": false, "code": "job_not_found"})),
        Err(e) => internal(e),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Folder {
    pub id: String,
    pub name: String,
    pub order: u32,
}

/// True when `id` names a defined cron folder.
pub fn folder_exists(gw: &Gateway, id: &str) -> bool {
    load_folders(&gw.dash.ext.home())
        .map(|f| f.iter().any(|f| f.id == id))
        .unwrap_or(false)
}

fn folders_file(home: &Path) -> PathBuf {
    home.join("cron_folders.json")
}

fn load_folders(home: &Path) -> anyhow::Result<Vec<Folder>> {
    match std::fs::read_to_string(folders_file(home)) {
        Ok(s) if s.trim().is_empty() => Ok(vec![]),
        Ok(s) => Ok(serde_json::from_str(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

fn save_folders(home: &Path, f: &[Folder]) -> anyhow::Result<()> {
    std::fs::create_dir_all(home)?;
    crate::store::atomic_write(
        &folders_file(home),
        serde_json::to_string_pretty(f)?.as_bytes(),
    )
}

fn folder_name(b: &Map<String, Value>) -> Result<String, Response> {
    let name = match b.get("name") {
        Some(Value::String(s)) => s.split_whitespace().collect::<Vec<_>>().join(" "),
        _ => return Err(coded(400, "invalid_name", "`name` is required")),
    };
    if name.is_empty() || name.chars().count() > MAX_FOLDER_NAME {
        return Err(coded(
            400,
            "invalid_name",
            &format!("`name` must be 1-{MAX_FOLDER_NAME} characters"),
        ));
    }
    Ok(name)
}

fn folder_create(gw: &Gateway, req: &Request) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = match folder_name(&b) {
        Ok(n) => n,
        Err(r) => return r,
    };
    let home = gw.dash.ext.home();
    let _g = gw.dash.ext.folders_lock.lock().unwrap();
    let mut all = match load_folders(&home) {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    if all.len() >= MAX_FOLDERS {
        return coded(409, "too_many_folders", "too many cron folders");
    }
    if all.iter().any(|f| f.name.eq_ignore_ascii_case(&name)) {
        return coded(409, "duplicate_name", "a folder with that name exists");
    }
    let f = Folder {
        id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
        name,
        order: all.iter().map(|f| f.order + 1).max().unwrap_or(0),
    };
    all.push(f.clone());
    match save_folders(&home, &all) {
        Ok(()) => Response::json(201, &serde_json::to_value(&f).unwrap_or(json!({}))),
        Err(e) => internal(e),
    }
}

fn folder_rename(gw: &Gateway, req: &Request, id: &str) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = match folder_name(&b) {
        Ok(n) => n,
        Err(r) => return r,
    };
    let home = gw.dash.ext.home();
    let _g = gw.dash.ext.folders_lock.lock().unwrap();
    let mut all = match load_folders(&home) {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    if all
        .iter()
        .any(|f| f.id != id && f.name.eq_ignore_ascii_case(&name))
    {
        return coded(409, "duplicate_name", "a folder with that name exists");
    }
    let Some(f) = all.iter_mut().find(|f| f.id == id) else {
        return Response::error(404, "not_found", "no such folder");
    };
    f.name = name;
    let out = f.clone();
    match save_folders(&home, &all) {
        Ok(()) => Response::json(200, &serde_json::to_value(&out).unwrap_or(json!({}))),
        Err(e) => internal(e),
    }
}

fn folder_delete(gw: &Gateway, id: &str) -> Response {
    let home = gw.dash.ext.home();
    let _g = gw.dash.ext.folders_lock.lock().unwrap();
    let mut all = match load_folders(&home) {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    let before = all.len();
    all.retain(|f| f.id != id);
    if all.len() == before {
        return Response::error(404, "not_found", "no such folder");
    }
    if let Err(e) = save_folders(&home, &all) {
        return internal(e);
    }
    // Jobs are never deleted with their folder: they just lose the filing.
    match gw.cron.clear_folder(id) {
        Ok(n) => Response::json(200, &json!({"ok": true, "jobs_unfiled": n})),
        Err(e) => internal(e),
    }
}

// ---------------------------------------------------------------------------------------------
// memory layers

fn mem_dir(gw: &Gateway) -> PathBuf {
    gw.engine
        .memory()
        .path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn doc_get(gw: &Gateway, file: &str) -> Response {
    let p = mem_dir(gw).join(file);
    match std::fs::read_to_string(&p) {
        Ok(c) => Response::json(200, &json!({"file": file, "content": c, "exists": true})),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Response::json(200, &json!({"file": file, "content": "", "exists": false}))
        }
        Err(e) => internal(e.into()),
    }
}

fn content_field(b: &Map<String, Value>) -> Result<String, Response> {
    match b.get("content") {
        Some(Value::String(s)) if s.len() <= MAX_DOC_BYTES => Ok(s.clone()),
        Some(Value::String(_)) => Err(coded(413, "too_large", "`content` is too large")),
        _ => Err(coded(
            400,
            "invalid_content",
            "`content` (string) is required",
        )),
    }
}

fn doc_put(gw: &Gateway, req: &Request, file: &str) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let content = match content_field(&b) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let dir = mem_dir(gw);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return internal(e.into());
    }
    match crate::store::atomic_write(&dir.join(file), content.as_bytes()) {
        Ok(()) => Response::json(
            200,
            &json!({"ok": true, "file": file, "bytes": content.len()}),
        ),
        Err(e) => internal(e),
    }
}

fn history_get(gw: &Gateway, req: &Request) -> Response {
    let dir = mem_dir(gw);
    let now = chrono::Utc::now();
    if let Some(d) = req.query.get("date").filter(|d| !d.is_empty()) {
        let Ok(date) = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d") else {
            return coded(400, "invalid_date", "`date` must be YYYY-MM-DD");
        };
        let p = crate::memlayers::history_dir(&dir).join(format!("{date}.md"));
        return match std::fs::read_to_string(&p) {
            Ok(c) => Response::json(200, &json!({"date": date.to_string(), "content": c})),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Response::error(404, "not_found", "no history for that date")
            }
            Err(e) => internal(e.into()),
        };
    }
    let days = crate::memlayers::read_history(&dir);
    let listed: Vec<Value> = days
        .iter()
        .map(|d| json!({"date": d.date.to_string(), "entries": d.lines.len()}))
        .collect();
    Response::json(
        200,
        &json!({
            "days": listed,
            "content": crate::memlayers::render_history(&days, now, None),
        }),
    )
}

fn history_put(gw: &Gateway, req: &Request) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let content = match content_field(&b) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let date = match b.get("date") {
        None | Some(Value::Null) => chrono::Utc::now().date_naive(),
        Some(Value::String(s)) => match chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            Ok(d) => d,
            Err(_) => return coded(400, "invalid_date", "`date` must be YYYY-MM-DD"),
        },
        Some(_) => return coded(400, "invalid_date", "`date` must be YYYY-MM-DD"),
    };
    let hd = crate::memlayers::history_dir(&mem_dir(gw));
    if let Err(e) = std::fs::create_dir_all(&hd) {
        return internal(e.into());
    }
    match crate::store::atomic_write(&hd.join(format!("{date}.md")), content.as_bytes()) {
        Ok(()) => Response::json(200, &json!({"ok": true, "date": date.to_string()})),
        Err(e) => internal(e),
    }
}

/// `history_idle_hours` is clamped to this range (a session idle that long is consolidated).
pub const IDLE_HOURS: (f64, f64) = (0.5, 24.0);

fn settings_json(home: &Path) -> Value {
    let s: crate::memcfg::MemorySettings =
        crate::memcfg::section_from(&home.join("config.toml"), "memory");
    json!({
        "history_idle_hours": s.history_idle_hours.clamp(IDLE_HOURS.0, IDLE_HOURS.1),
        "history_max_days": s.history_max_days,
    })
}

fn settings_put(gw: &Gateway, req: &Request) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut hours = None;
    let mut days = None;
    if let Some(v) = b.get("history_idle_hours") {
        match v.as_f64().filter(|h| h.is_finite()) {
            Some(h) => hours = Some(h.clamp(IDLE_HOURS.0, IDLE_HOURS.1)),
            None => {
                return coded(
                    400,
                    "invalid_setting",
                    "`history_idle_hours` must be a number",
                )
            }
        }
    }
    if let Some(v) = b.get("history_max_days") {
        match v.as_i64().filter(|d| (0..=36_500).contains(d)) {
            Some(d) => days = Some(d),
            None => {
                return coded(
                    400,
                    "invalid_setting",
                    "`history_max_days` must be an integer 0-36500",
                )
            }
        }
    }
    if hours.is_none() && days.is_none() {
        return coded(
            400,
            "invalid_setting",
            "give `history_idle_hours` and/or `history_max_days`",
        );
    }
    let home = gw.dash.ext.home();
    let file = home.join("config.toml");
    let mut table = match std::fs::read_to_string(&file) {
        Ok(s) => match s.parse::<toml::Table>() {
            Ok(t) => t,
            Err(e) => return internal(anyhow::anyhow!("config.toml is not valid TOML: {e}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return internal(e.into()),
    };
    let mem = table
        .entry("memory")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(mem) = mem.as_table_mut() else {
        return internal(anyhow::anyhow!("[memory] in config.toml is not a table"));
    };
    if let Some(h) = hours {
        mem.insert("history_idle_hours".into(), toml::Value::Float(h));
    }
    if let Some(d) = days {
        mem.insert("history_max_days".into(), toml::Value::Integer(d));
    }
    let text = match toml::to_string_pretty(&table) {
        Ok(t) => t,
        Err(e) => return internal(e.into()),
    };
    if let Err(e) = std::fs::create_dir_all(&home)
        .map_err(anyhow::Error::from)
        .and_then(|_| crate::store::atomic_write(&file, text.as_bytes()))
    {
        return internal(e);
    }
    let mut out = settings_json(&home);
    out["ok"] = json!(true);
    Response::json(200, &out)
}

// ---------------------------------------------------------------------------------------------
// portability

/// Names an import must never carry: credentials stay with the install they belong to.
fn forbidden_member(name: &str) -> bool {
    // Normalise like tar does: empty and `.` components vanish (`.//x`, `./x`, `a/./x`).
    let top = name
        .split('/')
        .find(|c| !c.is_empty() && *c != ".")
        .unwrap_or("")
        .to_ascii_lowercase();
    crate::gwctl::SECRET_FILES
        .iter()
        .any(|f| f.eq_ignore_ascii_case(&top))
        || crate::gwctl::RUNTIME_FILES
            .iter()
            .any(|f| f.eq_ignore_ascii_case(&top))
        || top == "snapshots"
}

fn unsafe_member(name: &str) -> bool {
    name.starts_with('/') || name.split('/').any(|c| c == "..")
}

fn scratch(home: &Path, tag: &str) -> PathBuf {
    home.join(format!(
        ".portability-{tag}-{}.tar.gz",
        uuid::Uuid::new_v4().simple()
    ))
}

async fn export(gw: &Arc<Gateway>) -> Response {
    let home = gw.dash.ext.home();
    let out = scratch(&home, "export");
    let (h2, o2) = (home.clone(), out.clone());
    let res = tokio::task::spawn_blocking(move || {
        // The scratch file lives in the home, so keep it out of its own archive.
        let r = crate::gwctl::snapshot_cmd(&h2, Some(o2.clone()), false);
        r.and_then(|_| Ok(std::fs::read(&o2)?))
    })
    .await;
    let _ = std::fs::remove_file(&out);
    match res {
        Ok(Ok(bytes)) => {
            let name = format!(
                "dev-team-export-{}.tar.gz",
                chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
            );
            Response::bytes(200, "application/gzip", bytes)
                .with_header(
                    "Content-Disposition",
                    &format!("attachment; filename=\"{name}\""),
                )
                .with_header("Cache-Control", "no-store")
        }
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e.into()),
    }
}

struct Listing {
    entries: Vec<String>,
}

fn list_archive(file: &Path) -> Result<Listing, Response> {
    let o = std::process::Command::new("tar")
        .arg("-tzf")
        .arg(file)
        .output()
        .map_err(|e| internal(e.into()))?;
    if !o.status.success() {
        return Err(coded(
            400,
            "invalid_archive",
            &format!(
                "not a readable tar.gz archive: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
        ));
    }
    Ok(Listing {
        entries: String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(String::from)
            .collect(),
    })
}

/// Check the request body is a usable archive; returns its scratch file and listing.
fn stage(gw: &Gateway, req: &Request) -> Result<(PathBuf, Listing), Response> {
    if req.body.is_empty() {
        return Err(coded(
            400,
            "empty_archive",
            "send the .tar.gz archive as the request body",
        ));
    }
    let home = gw.dash.ext.home();
    std::fs::create_dir_all(&home).map_err(|e| internal(e.into()))?;
    let f = scratch(&home, "import");
    std::fs::write(&f, &req.body).map_err(|e| internal(e.into()))?;
    match list_archive(&f) {
        Ok(l) => Ok((f, l)),
        Err(r) => {
            let _ = std::fs::remove_file(&f);
            Err(r)
        }
    }
}

fn problems(l: &Listing) -> (Vec<String>, Vec<String>) {
    let bad: Vec<String> = l
        .entries
        .iter()
        .filter(|n| unsafe_member(n))
        .cloned()
        .collect();
    let blocked: Vec<String> = l
        .entries
        .iter()
        .filter(|n| forbidden_member(n))
        .cloned()
        .collect();
    (bad, blocked)
}

async fn preview(gw: &Arc<Gateway>, req: &Request) -> Response {
    let (f, l) = match stage(gw, req) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let _ = std::fs::remove_file(&f);
    let home = gw.dash.ext.home();
    let (bad, blocked) = problems(&l);
    let files: Vec<&String> = l.entries.iter().filter(|n| !n.ends_with('/')).collect();
    let overwrites = files
        .iter()
        .filter(|n| home.join(n.trim_start_matches("./")).exists())
        .count();
    Response::json(
        200,
        &json!({
            "ok": bad.is_empty() && blocked.is_empty(),
            "entries": l.entries.len(),
            "files": files.len(),
            "would_overwrite": overwrites,
            "listed": files.iter().take(PREVIEW_LISTED).collect::<Vec<_>>(),
            "unsafe_paths": bad,
            "refused_paths": blocked,
        }),
    )
}

async fn import(gw: &Arc<Gateway>, req: &Request) -> Response {
    if !matches!(
        req.query.get("confirm").map(String::as_str),
        Some("1" | "true")
    ) {
        return coded(
            400,
            "confirmation_required",
            "importing overwrites files in the install; preview first, then repeat with ?confirm=1",
        );
    }
    let (f, l) = match stage(gw, req) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let (bad, blocked) = problems(&l);
    if !bad.is_empty() || !blocked.is_empty() {
        let _ = std::fs::remove_file(&f);
        return Response::json(
            422,
            &json!({
                "error": {"code": "refused_archive",
                          "message": "the archive has unsafe or credential paths"},
                "code": "refused_archive",
                "unsafe_paths": bad, "refused_paths": blocked,
            }),
        );
    }
    let home = gw.dash.ext.home();
    let (h2, f2) = (home.clone(), f.clone());
    // The gateway is the running process, so the "stop the gateway first" guard is moot; the
    // restore still takes a safety snapshot of the current state first.
    let res =
        tokio::task::spawn_blocking(move || crate::gwctl::restore_cmd(&h2, Some(f2), false, true))
            .await;
    let _ = std::fs::remove_file(&f);
    match res {
        Ok(Ok(msg)) => Response::json(
            200,
            &json!({"ok": true, "message": msg, "files": l.entries.len()}),
        ),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e.into()),
    }
}

// ---------------------------------------------------------------------------------------------
// send-message

async fn send_message(gw: &Arc<Gateway>, req: &Request) -> Response {
    let b = match parse_json_object(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let text = match b.get("text") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return coded(400, "invalid_text", "`text` is required"),
    };
    if text.chars().count() > MAX_MESSAGE_CHARS {
        return coded(413, "too_large", "`text` is too long");
    }
    let title = match b.get("title") {
        None | Some(Value::Null) => "Message".to_string(),
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().chars().take(120).collect(),
        Some(_) => return coded(400, "invalid_title", "`title` must be a non-empty string"),
    };
    // Block Kit blocks are accepted for the Slack-shaped callers; `text` is the portable body.
    if let Some(bl) = b.get("blocks") {
        if !bl.is_array() && !bl.is_null() {
            return coded(400, "invalid_blocks", "`blocks` must be a list");
        }
    }
    let to_chat = matches!(
        b.get("session").and_then(|v| v.as_str()),
        Some("slack" | "telegram" | "messaging")
    );
    let route = if to_chat {
        Route::Messaging
    } else {
        Route::Inbox
    };
    let post = Post {
        source: "send_message".into(),
        key: None,
        title,
        body: text,
        priority: Priority::Default,
        session: None,
    };
    let router = gw.dash.ext.router();
    match router.post(&route, &post).await {
        Ok(d) => {
            let mut to = vec![];
            if d.inbox {
                to.push("dashboard".to_string());
            }
            if let Some(c) = &d.chat {
                to.push(c.clone());
            }
            Response::json(
                200,
                &json!({"ok": true, "delivered_to": to, "fell_back": d.fell_back}),
            )
        }
        Err(e) => coded(502, "delivery_failed", &format!("{e:#}")),
    }
}

// ---------------------------------------------------------------------------------------------
// system

fn cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Fields that never change while the gateway runs.
fn static_fields() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "cpus": cores(),
            "pid": std::process::id(),
        })
    })
}

fn system_json(gw: &Gateway) -> Value {
    let mut v = static_fields().clone();
    let pid = std::process::id();
    v["uptime_secs"] = json!(crate::gwctl::health_json()["uptime_secs"].as_u64());
    v["rss_mb"] = json!(crate::gwctl::rss_mb(pid));
    v["load_avg"] = json!(crate::runs::load_average());
    v["mem_free_mb"] = json!(crate::runs::free_memory_mb());
    let (active, total) = crate::runs::registry().counts();
    v["runs"] = json!({"active": active, "total": total});
    v["sessions_running"] = json!(gw.active_sessions().len());
    v["time"] = json!(chrono::Utc::now().to_rfc3339());
    v
}

#[cfg(test)]
mod member_tests {
    use super::forbidden_member;

    #[test]
    fn forbidden_member_resists_path_and_case_tricks() {
        for n in [
            "gateway.token",
            "./gateway.token",
            ".//gateway.token",
            "././gateway_signing.key",
            "Gateway.Token",
            "GATEWAY_SIGNING.KEY",
            "./gateway_revoked.json",
            "gateway_internal.secret",
            "Snapshots/x",
            "gateway.pid",
        ] {
            assert!(forbidden_member(n), "{n}");
        }
        assert!(!forbidden_member("data/a.txt"));
        assert!(!forbidden_member("./data/gateway.token"));
    }
}
