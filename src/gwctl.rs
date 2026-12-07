//! Gateway control commands: `gateway-pid`, `restart`, `resume`, `status`,
//! `snapshot`, `restore`, `update`, plus the counters behind `/api/health`.
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------
// process counters (served by /api/health)

static STARTED: OnceLock<(Instant, chrono::DateTime<chrono::Utc>)> = OnceLock::new();
static MESSAGES: AtomicU64 = AtomicU64::new(0);
static TOOL_CALLS: AtomicU64 = AtomicU64::new(0);

pub fn mark_started() {
    let _ = STARTED.set((Instant::now(), chrono::Utc::now()));
}
pub fn note_message() {
    MESSAGES.fetch_add(1, Ordering::Relaxed);
}
pub fn note_tool() {
    TOOL_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// Resident set size of `pid` in MB, via `ps` (None when unavailable).
pub fn rss_mb(pid: u32) -> Option<f64> {
    let o = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kb: f64 = String::from_utf8_lossy(&o.stdout).trim().parse().ok()?;
    Some((kb / 1024.0 * 10.0).round() / 10.0)
}

pub fn health_json() -> Value {
    let pid = std::process::id();
    let (uptime, since) = match STARTED.get() {
        Some((i, t)) => (i.elapsed().as_secs(), Some(t.to_rfc3339())),
        None => (0, None),
    };
    json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": pid,
        "started_at": since,
        "uptime_secs": uptime,
        "messages": MESSAGES.load(Ordering::Relaxed),
        "tool_calls": TOOL_CALLS.load(Ordering::Relaxed),
        "rss_mb": rss_mb(pid),
    })
}

/// JSON rows for background runs (served by the dashboard API).
pub fn runs_json(runs: &[crate::runs::RunInfo]) -> Vec<Value> {
    runs.iter()
        .map(|r| {
            json!({
                "id": r.id, "agent": r.agent, "prompt": r.prompt_head, "parent": r.parent,
                "session_id": r.session_id, "state": r.state.as_str(), "result": r.result,
                "error": r.error, "elapsed_secs": r.elapsed_secs, "keep": r.keep,
                "released": r.released,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// gateway record files (<home>/gateway.json, <home>/last-stop.json)

pub fn gateway_json_path(home: &Path) -> PathBuf {
    home.join("gateway.json")
}
pub fn last_stop_path(home: &Path) -> PathBuf {
    home.join("last-stop.json")
}

/// Record where the gateway listens so the CLI can reach it.
pub fn write_gateway_record(home: &Path, addr: &str, tick: u64) -> Result<()> {
    let v = json!({"addr": addr, "tick": tick, "pid": std::process::id()});
    crate::store::atomic_write(&gateway_json_path(home), v.to_string().as_bytes())
}
pub fn clear_gateway_record(home: &Path) {
    let _ = std::fs::remove_file(gateway_json_path(home));
}
pub fn read_gateway_record(home: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(gateway_json_path(home)).ok()?).ok()
}

/// Remember which sessions had a turn in flight when the gateway stopped (for `resume`).
pub fn write_last_stop(home: &Path, sessions: &[String]) -> Result<()> {
    let v = json!({"at": chrono::Utc::now().to_rfc3339(), "sessions": sessions});
    crate::store::atomic_write(&last_stop_path(home), v.to_string().as_bytes())
}
pub fn read_last_stop(home: &Path) -> Vec<String> {
    std::fs::read(last_stop_path(home))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| {
            v["sessions"].as_array().map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// HTTP client

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .context("http client")
}

/// `host:port` of the running gateway (explicit port wins, else the recorded address).
pub fn gateway_addr(home: &Path, port: Option<u16>) -> Option<String> {
    if let Some(p) = port {
        return Some(format!("127.0.0.1:{p}"));
    }
    read_gateway_record(home)?["addr"]
        .as_str()
        .map(|a| a.replace("0.0.0.0", "127.0.0.1"))
}

/// Fetch `/api/health`; None when nothing answers.
pub async fn probe_health(addr: &str) -> Option<Value> {
    let r = client()
        .ok()?
        .get(format!("http://{addr}/api/health"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    r.json().await.ok()
}

fn master_token(home: &Path) -> Result<String> {
    let configured = std::env::var("DEV_TEAM_GATEWAY_TOKEN").ok();
    Ok(crate::httpgw::auth::Auth::load(home, configured)?
        .master_token()
        .to_string())
}

async fn api(
    home: &Path,
    addr: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    timeout: Duration,
) -> Result<(u16, Value)> {
    let mut rb = client()?
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(master_token(home)?)
        .timeout(timeout);
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    let r = rb
        .send()
        .await
        .with_context(|| format!("gateway at {addr} not reachable"))?;
    let code = r.status().as_u16();
    let text = r.text().await.unwrap_or_default();
    Ok((
        code,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    ))
}

fn err_text(v: &Value) -> String {
    v["error"]["message"]
        .as_str()
        .or_else(|| v["message"].as_str())
        .or_else(|| v.as_str())
        .unwrap_or("request failed")
        .to_string()
}

// ---------------------------------------------------------------------------------------------
// gateway-pid

/// Single line of JSON naming the pid holding the gateway pid file.
pub fn gateway_pid_report() -> (Value, i32) {
    match crate::ops::gateway_running() {
        Some(pid) => (
            json!({"holder": "process", "pid": pid, "alive": true, "source": "pid_file"}),
            0,
        ),
        None => (json!({"holder": "nobody"}), 0),
    }
}

// ---------------------------------------------------------------------------------------------
// status

pub fn fmt_uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Lines describing the gateway from its health answer; flags version skew.
pub fn render_gateway_health(h: &Value, binary_version: &str) -> String {
    let gw_ver = h["version"].as_str().unwrap_or("?");
    let mut o = String::new();
    o += &format!(
        "uptime:    {}\n",
        fmt_uptime(h["uptime_secs"].as_u64().unwrap_or(0))
    );
    o += &format!(
        "activity:  {} messages, {} tool calls\n",
        h["messages"].as_u64().unwrap_or(0),
        h["tool_calls"].as_u64().unwrap_or(0)
    );
    if let Some(r) = h["rss_mb"].as_f64() {
        o += &format!("memory:    {r:.1} MB (gateway RSS)\n");
    }
    if gw_ver == binary_version {
        o += &format!("Version:   {binary_version}\n");
    } else {
        o += &format!(
            "Version:   {binary_version} (gateway is running {gw_ver}: skewed, run `dev-team restart`)\n"
        );
    }
    o
}

/// Full status text and whether the gateway answered (exit code 1 when not).
pub async fn status(cfg: &crate::config::Config) -> Result<(String, bool)> {
    let home = crate::paths::home();
    let mut text = crate::ops::status_report(cfg)?;
    let pid = crate::ops::gateway_running();
    let mut up = false;
    if let Some(addr) = gateway_addr(&home, None) {
        if let Some(h) = probe_health(&addr).await {
            up = true;
            text = text.replacen(
                "gateway:   running",
                &format!("gateway:   running on http://{addr}"),
                1,
            );
            text += &render_gateway_health(&h, env!("CARGO_PKG_VERSION"));
        }
    } else if pid.is_some() {
        // A scheduler-only gateway has no port to ask: the live pid is the answer.
        up = true;
        text += &format!("Version:   {}\n", env!("CARGO_PKG_VERSION"));
        if let Some(r) = pid.and_then(rss_mb) {
            text += &format!("memory:    {r:.1} MB (gateway RSS)\n");
        }
    }
    Ok((text, up))
}

// ---------------------------------------------------------------------------------------------
// usage window

/// Validate `--days` / `--since`: mutually exclusive, days clamped to 1..=365, since is a date.
pub fn usage_window(
    days: Option<u32>,
    since: Option<&str>,
) -> std::result::Result<(Option<u32>, Option<chrono::DateTime<chrono::Utc>>), String> {
    match (days, since) {
        (Some(_), Some(_)) => Err("--days and --since cannot be combined".into()),
        (d, None) => Ok((d.map(|d| d.clamp(1, 365)), None)),
        (None, Some(s)) => {
            let day = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                .map_err(|_| format!("invalid --since `{s}` (expected YYYY-MM-DD)"))?;
            let at = day.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
            Ok((None, Some(at)))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// gateway log

pub fn gateway_log_path(home: &Path) -> PathBuf {
    let p = home.join("gateway.log");
    if p.exists() {
        return p;
    }
    let svc = home.join("logs/service.log");
    if svc.exists() {
        svc
    } else {
        p
    }
}

fn level_rank(l: &str) -> Option<u8> {
    match l.to_ascii_lowercase().as_str() {
        "trace" | "debug" => Some(0),
        "info" => Some(1),
        "warn" | "warning" => Some(2),
        "error" | "fatal" => Some(3),
        _ => None,
    }
}

/// Keep lines at or above `min`; lines that carry no level token are kept when `min` is debug/info.
pub fn filter_level(lines: Vec<String>, min: Option<&str>) -> Result<Vec<String>> {
    let Some(min) = min else { return Ok(lines) };
    let want = level_rank(min)
        .ok_or_else(|| anyhow!("unknown --level `{min}` (debug|info|warn|error)"))?;
    Ok(lines.into_iter().filter(|l| line_passes(l, want)).collect())
}

fn line_passes(l: &str, want: u8) -> bool {
    let up = l.to_ascii_uppercase();
    let got = [
        ("ERROR", 3u8),
        ("WARN", 2),
        ("INFO", 1),
        ("DEBUG", 0),
        ("TRACE", 0),
    ]
    .iter()
    .find(|(t, _)| {
        up.split(|c: char| !c.is_ascii_alphabetic())
            .any(|w| w == *t)
    })
    .map(|(_, r)| *r);
    match got {
        Some(r) => r >= want,
        None => want <= 1,
    }
}

/// Rotate `gateway.log` to `gateway.log.1` once it passes `max` bytes.
pub fn rotate_log(path: &Path, max: u64) {
    if std::fs::metadata(path)
        .map(|m| m.len() > max)
        .unwrap_or(false)
    {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, old);
    }
}

pub async fn gateway_logs(n: usize, level: Option<&str>, follow: bool) -> Result<()> {
    let path = gateway_log_path(&crate::paths::home());
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let all: Vec<String> = text.lines().map(str::to_string).collect();
    let all = filter_level(all, level)?;
    for l in &all[all.len().saturating_sub(n)..] {
        println!("{}", crate::redact::redact(l));
    }
    if !follow {
        return Ok(());
    }
    let mut pos = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len < pos {
            pos = 0; // rotated
        }
        if len > pos {
            use std::io::{Read, Seek, SeekFrom};
            if let Ok(mut f) = std::fs::File::open(&path) {
                let _ = f.seek(SeekFrom::Start(pos));
                let mut buf = String::new();
                let _ = f.read_to_string(&mut buf);
                pos = len;
                let lines: Vec<String> = buf.lines().map(str::to_string).collect();
                for l in filter_level(lines, level)? {
                    println!("{}", crate::redact::redact(&l));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// restart / resume

fn spawn_gateway(home: &Path, addr: Option<&str>, tick: u64) -> Result<u32> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().context("resolve dev-team binary")?;
    rotate_log(&home.join("gateway.log"), 10 * 1024 * 1024);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("gateway.log"))
        .context("open gateway.log")?;
    let mut c = std::process::Command::new(exe);
    c.arg("gateway").args(["--tick", &tick.to_string()]);
    if let Some(a) = addr {
        c.args(["--listen", a]);
    }
    let child = c
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("spawn gateway")?;
    Ok(child.id())
}

pub async fn restart_cmd(port: Option<u16>) -> Result<String> {
    let home = crate::paths::home();
    let rec = read_gateway_record(&home);
    let addr = rec
        .as_ref()
        .and_then(|r| r["addr"].as_str().map(str::to_string))
        .or_else(|| port.map(|p| format!("127.0.0.1:{p}")));
    let tick = rec.as_ref().and_then(|r| r["tick"].as_u64()).unwrap_or(30);
    let mut out = vec![];
    if crate::service::installed() {
        let msg = crate::service::run(crate::service::ServiceCmd::Restart(
            crate::service::CtlOpts {
                flavor: None,
                dry_run: false,
            },
        ))?;
        out.push(
            format!("restarted via the service manager {msg}")
                .trim()
                .to_string(),
        );
    } else {
        out.push(crate::ops::stop_gateway().await?);
        let pid = spawn_gateway(&home, addr.as_deref(), tick)?;
        out.push(format!(
            "started gateway (pid {pid}); log: {}",
            home.join("gateway.log").display()
        ));
    }
    // Wait for the new process to answer.
    if let Some(a) = addr {
        for _ in 0..50 {
            if let Some(h) = probe_health(&a).await {
                out.push(format!(
                    "gateway answering on http://{a} (version {})",
                    h["version"].as_str().unwrap_or("?")
                ));
                return Ok(out.join("\n"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        bail!(
            "{}\ngateway did not answer on {a} within 10s",
            out.join("\n")
        );
    }
    Ok(out.join("\n"))
}

pub async fn resume_cmd(
    home: &Path,
    port: Option<u16>,
    all: bool,
    names: Vec<String>,
) -> Result<String> {
    let addr = gateway_addr(home, port).filter(|_| true).ok_or_else(|| {
        anyhow!("no gateway running (nothing recorded); start `dev-team gateway --listen ...`")
    })?;
    if probe_health(&addr).await.is_none() {
        bail!("gateway on {addr} not reachable");
    }
    let store = crate::store::sessions::SessionStore::default_location();
    let mut ids: Vec<String> = vec![];
    if names.is_empty() {
        ids = read_last_stop(home);
        if ids.is_empty() && !all {
            return Ok("nothing to resume: the last stop did not cut any chat".into());
        }
    } else {
        for n in &names {
            ids.push(store.resolve(n)?);
        }
    }
    if all && names.is_empty() {
        for m in store.list().unwrap_or_default() {
            if !m.closed && !ids.contains(&m.id) && read_last_stop(home).contains(&m.id) {
                ids.push(m.id);
            }
        }
    }
    let mut lines = vec![];
    let futs = ids.iter().map(|id| {
        let addr = addr.clone();
        let home = home.to_path_buf();
        let id = id.clone();
        async move {
            let r = api(
                &home,
                &addr,
                reqwest::Method::POST,
                &format!("/api/sessions/{id}/turns"),
                Some(json!({"text": "Your previous turn was interrupted by a restart. Continue where you left off."})),
                Duration::from_secs(3600),
            )
            .await;
            (id, r)
        }
    });
    for (id, r) in futures::future::join_all(futs).await {
        let short = &id[..id.len().min(8)];
        match r {
            Ok((200, _)) => lines.push(format!("{short}: resumed")),
            Ok((_, v)) => lines.push(format!("{short}: refused: {}", err_text(&v))),
            Err(e) => lines.push(format!("{short}: failed: {e:#}")),
        }
    }
    Ok(lines.join("\n"))
}

// ---------------------------------------------------------------------------------------------
// spawn (background runs on the gateway)

#[derive(clap::Subcommand, Debug)]
pub enum SpawnCmd {
    /// List background runs on the running gateway.
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Show one run (id or prefix).
    Status {
        id: String,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Send a message to a run: steers it while running, queues it with --queue.
    Steer {
        id: String,
        text: Vec<String>,
        #[arg(long)]
        queue: bool,
        #[arg(long)]
        port: Option<u16>,
    },
    /// End a continuable run (or cancel a queued one).
    Release {
        id: String,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Cancel a running run.
    Cancel {
        id: String,
        #[arg(long)]
        port: Option<u16>,
    },
}

fn run_line(r: &Value) -> String {
    format!(
        "{}  {:9}  {:>6.1}s  {}  {}",
        r["id"].as_str().unwrap_or("?"),
        r["state"].as_str().unwrap_or("?"),
        r["elapsed_secs"].as_f64().unwrap_or(0.0),
        r["agent"].as_str().unwrap_or(""),
        r["prompt"].as_str().unwrap_or("")
    )
}

async fn list_runs(home: &Path, addr: &str) -> Result<Vec<Value>> {
    let (code, v) = api(
        home,
        addr,
        reqwest::Method::GET,
        "/api/runs",
        None,
        Duration::from_secs(5),
    )
    .await?;
    if code != 200 {
        bail!("{}", err_text(&v));
    }
    Ok(v.as_array().cloned().unwrap_or_default())
}

fn pick_run<'a>(runs: &'a [Value], id: &str) -> Result<&'a Value> {
    let m: Vec<&Value> = runs
        .iter()
        .filter(|r| r["id"].as_str().is_some_and(|i| i.starts_with(id)))
        .collect();
    match m.len() {
        1 => Ok(m[0]),
        0 => bail!("no such run `{id}`"),
        _ => bail!("ambiguous run id `{id}`"),
    }
}

pub async fn spawn_cmd(home: &Path, cmd: SpawnCmd) -> Result<String> {
    let port = match &cmd {
        SpawnCmd::List { port, .. }
        | SpawnCmd::Status { port, .. }
        | SpawnCmd::Steer { port, .. }
        | SpawnCmd::Release { port, .. }
        | SpawnCmd::Cancel { port, .. } => *port,
    };
    let addr = gateway_addr(home, port)
        .ok_or_else(|| anyhow!("no gateway running (runs live in the gateway process)"))?;
    let runs = list_runs(home, &addr).await?;
    let is_cancel = matches!(cmd, SpawnCmd::Cancel { .. });
    match cmd {
        SpawnCmd::List { json, .. } => {
            if json {
                return Ok(serde_json::to_string_pretty(&runs)?);
            }
            if runs.is_empty() {
                return Ok("no runs".into());
            }
            Ok(runs.iter().map(run_line).collect::<Vec<_>>().join("\n"))
        }
        SpawnCmd::Status { id, .. } => Ok(serde_json::to_string_pretty(pick_run(&runs, &id)?)?),
        SpawnCmd::Cancel { id, .. } | SpawnCmd::Release { id, .. } => {
            let verb = if is_cancel { "cancel" } else { "release" };
            let full = pick_run(&runs, &id)?["id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let (code, v) = api(
                home,
                &addr,
                reqwest::Method::POST,
                &format!("/api/runs/{full}/{verb}"),
                None,
                Duration::from_secs(5),
            )
            .await?;
            if code != 200 {
                bail!("{}", err_text(&v));
            }
            Ok(v["message"].as_str().unwrap_or("ok").to_string())
        }
        SpawnCmd::Steer {
            id, text, queue, ..
        } => {
            let msg = text.join(" ");
            if msg.trim().is_empty() {
                bail!("steer needs message text");
            }
            let full = pick_run(&runs, &id)?["id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let (code, v) = api(
                home,
                &addr,
                reqwest::Method::POST,
                &format!("/api/runs/{full}/steer"),
                Some(json!({"text": msg, "mode": if queue { "queue" } else { "steer" }})),
                Duration::from_secs(30),
            )
            .await?;
            if code != 200 {
                bail!("{}", err_text(&v));
            }
            Ok(v["message"].as_str().unwrap_or("sent").to_string())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// snapshot / restore

/// Files never captured unless `--include-secrets`.
pub(crate) const SECRET_FILES: &[&str] = &[
    "gateway.token",
    "gateway_signing.key",
    "gateway_revoked.json",
    "gateway_internal.secret",
];
/// Runtime files that make no sense to restore.
pub(crate) const RUNTIME_FILES: &[&str] = &[
    "gateway.pid",
    "gateway.json",
    "last-stop.json",
    "gateway.log",
];

pub fn snapshots_dir(home: &Path) -> PathBuf {
    home.join("snapshots")
}

fn tar_excludes(include_secrets: bool) -> Vec<String> {
    let mut ex: Vec<String> = vec!["./snapshots".into()];
    ex.extend(RUNTIME_FILES.iter().map(|f| format!("./{f}")));
    if !include_secrets {
        ex.extend(SECRET_FILES.iter().map(|f| format!("./{f}")));
    }
    ex
}

pub fn snapshot_cmd(home: &Path, out: Option<PathBuf>, include_secrets: bool) -> Result<String> {
    if !home.is_dir() {
        bail!("{} does not exist; nothing to snapshot", home.display());
    }
    let dest = match out {
        Some(p) => p,
        None => snapshots_dir(home).join(format!(
            "snapshot-{}.tar.gz",
            chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
        )),
    };
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut c = std::process::Command::new("tar");
    c.arg("-czf").arg(&dest);
    for e in tar_excludes(include_secrets) {
        c.args(["--exclude", &e]);
    }
    c.arg("-C").arg(home).arg(".");
    let o = c.output().context("run tar")?;
    if !o.status.success() {
        let _ = std::fs::remove_file(&dest);
        bail!("tar failed: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    Ok(format!(
        "snapshot written: {} ({size} bytes)",
        dest.display()
    ))
}

pub fn list_snapshots(home: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(snapshots_dir(home))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.to_string_lossy().ends_with(".tar.gz"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub fn restore_cmd(home: &Path, file: Option<PathBuf>, list: bool, force: bool) -> Result<String> {
    if list {
        let s = list_snapshots(home);
        if s.is_empty() {
            return Ok("no snapshots".into());
        }
        return Ok(s
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let file = match file {
        Some(f) => f,
        None => list_snapshots(home).pop().ok_or_else(|| {
            anyhow!(
                "no snapshot given and none under {}",
                snapshots_dir(home).display()
            )
        })?,
    };
    if !file.is_file() {
        bail!("no such snapshot: {}", file.display());
    }
    if crate::ops::gateway_running().is_some() && !force {
        bail!("gateway is running; `dev-team stop` first (or pass --force)");
    }
    // Validate the archive lists cleanly and holds no escaping paths before touching anything.
    let l = std::process::Command::new("tar")
        .arg("-tzf")
        .arg(&file)
        .output()
        .context("run tar")?;
    if !l.status.success() {
        bail!(
            "not a readable snapshot: {}",
            String::from_utf8_lossy(&l.stderr).trim()
        );
    }
    for name in String::from_utf8_lossy(&l.stdout).lines() {
        if name.starts_with('/') || name.split('/').any(|c| c == "..") {
            bail!("refusing snapshot with unsafe path `{name}`");
        }
    }
    let safety = snapshot_cmd(home, None, true)?;
    std::fs::create_dir_all(home)?;
    let o = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&file)
        .arg("-C")
        .arg(home)
        .output()
        .context("run tar")?;
    if !o.status.success() {
        bail!(
            "restore failed: {}\n(safety copy: {safety})",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(format!(
        "restored {}\nprevious state saved first: {safety}",
        file.display()
    ))
}

// ---------------------------------------------------------------------------------------------
// update

/// Where the running binary was built from, when that checkout still exists.
fn source_checkout() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.join(".git").exists().then_some(p)
}

pub fn update_cmd(apply: bool) -> Result<String> {
    let v = env!("CARGO_PKG_VERSION");
    let Some(src) = source_checkout() else {
        return Ok(format!(
            "dev-team {v}\nno source checkout found; reinstall with `cargo install --git <repo> dev-team --locked`"
        ));
    };
    let hint = format!(
        "cd {} && git pull --ff-only && cargo install --path . --locked",
        src.display()
    );
    if !apply {
        return Ok(format!(
            "dev-team {v} (built from {})\nto update, run `dev-team update --yes` or:\n  {hint}",
            src.display()
        ));
    }
    for (prog, args) in [
        ("git", vec!["pull", "--ff-only"]),
        ("cargo", vec!["install", "--path", ".", "--locked"]),
    ] {
        let st = std::process::Command::new(prog)
            .args(&args)
            .current_dir(&src)
            .status()
            .with_context(|| format!("run {prog}"))?;
        if !st.success() {
            bail!("`{prog} {}` failed", args.join(" "));
        }
    }
    Ok("updated; run `dev-team restart` to load the new binary".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn mock_health(body: &'static str) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for s in l.incoming().take(4) {
                let mut s = s.unwrap();
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        addr
    }

    #[test]
    fn uptime_formats() {
        assert_eq!(fmt_uptime(5), "5s");
        assert_eq!(fmt_uptime(125), "2m 5s");
        assert_eq!(fmt_uptime(3 * 3600 + 120), "3h 2m");
        assert_eq!(fmt_uptime(2 * 86400 + 3600), "2d 1h 0m");
    }

    #[test]
    fn health_render_flags_skew() {
        let h = json!({"version": "0.0.1", "uptime_secs": 70, "messages": 3, "tool_calls": 9, "rss_mb": 42.5});
        let s = render_gateway_health(&h, "0.0.2");
        assert!(s.contains("1m 10s") && s.contains("3 messages, 9 tool calls"));
        assert!(s.contains("42.5 MB"));
        assert!(s.contains("skewed"), "{s}");
        let ok = render_gateway_health(&json!({"version": "0.0.2"}), "0.0.2");
        assert!(ok.contains("Version:   0.0.2\n") && !ok.contains("skewed"));
    }

    #[test]
    fn gateway_record_roundtrip_and_stop_record() {
        let d = tempfile::tempdir().unwrap();
        assert!(gateway_addr(d.path(), None).is_none());
        write_gateway_record(d.path(), "0.0.0.0:7878", 30).unwrap();
        assert_eq!(gateway_addr(d.path(), None).unwrap(), "127.0.0.1:7878");
        assert_eq!(gateway_addr(d.path(), Some(9)).unwrap(), "127.0.0.1:9");
        clear_gateway_record(d.path());
        assert!(read_gateway_record(d.path()).is_none());
        write_last_stop(d.path(), &["a".into(), "b".into()]).unwrap();
        assert_eq!(read_last_stop(d.path()), vec!["a", "b"]);
    }

    #[tokio::test]
    async fn probe_health_reads_mock_and_refuses_closed_port() {
        let addr = mock_health(r#"{"ok":true,"version":"9.9.9","uptime_secs":3}"#);
        let h = probe_health(&addr).await.unwrap();
        assert_eq!(h["version"], "9.9.9");
        let free = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        assert!(probe_health(&free).await.is_none());
    }

    #[test]
    fn snapshot_and_restore_roundtrip_skips_secrets() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        std::fs::create_dir_all(h.join("memory")).unwrap();
        std::fs::write(h.join("memory/m.jsonl"), "one").unwrap();
        std::fs::write(h.join("gateway.token"), "secret").unwrap();
        let out = h.join("snapshots/s.tar.gz");
        snapshot_cmd(h, Some(out.clone()), false).unwrap();
        let l = std::process::Command::new("tar")
            .arg("-tzf")
            .arg(&out)
            .output()
            .unwrap();
        let names = String::from_utf8_lossy(&l.stdout).to_string();
        assert!(names.contains("memory/m.jsonl"));
        assert!(
            !names.contains("gateway.token") && !names.contains("snapshots"),
            "{names}"
        );
        std::fs::write(h.join("memory/m.jsonl"), "changed").unwrap();
        let msg = restore_cmd(h, Some(out), false, true).unwrap();
        assert!(msg.contains("restored"));
        assert_eq!(
            std::fs::read_to_string(h.join("memory/m.jsonl")).unwrap(),
            "one"
        );
        assert_eq!(
            list_snapshots(h).len(),
            2,
            "restore takes a safety snapshot first"
        );
        assert!(restore_cmd(h, Some(h.join("nope.tar.gz")), false, true).is_err());
    }

    #[test]
    fn usage_window_rules() {
        assert!(usage_window(Some(3), Some("2026-01-01")).is_err());
        assert_eq!(usage_window(Some(9999), None).unwrap().0, Some(365));
        assert_eq!(usage_window(Some(0), None).unwrap().0, Some(1));
        let (d, s) = usage_window(None, Some("2026-03-04")).unwrap();
        assert!(d.is_none());
        assert_eq!(s.unwrap().to_rfc3339(), "2026-03-04T00:00:00+00:00");
        assert!(usage_window(None, Some("03/04")).is_err());
        assert_eq!(usage_window(None, None).unwrap(), (None, None));
    }

    #[test]
    fn level_filter_and_rotation() {
        let lines: Vec<String> = [
            "INFO start",
            "WARN slow",
            "ERROR boom",
            "plain line",
            "DEBUG x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            filter_level(lines.clone(), Some("warn")).unwrap(),
            vec!["WARN slow", "ERROR boom"]
        );
        assert_eq!(
            filter_level(lines.clone(), Some("error")).unwrap(),
            vec!["ERROR boom"]
        );
        assert_eq!(filter_level(lines.clone(), Some("info")).unwrap().len(), 4);
        assert!(filter_level(lines.clone(), Some("loud")).is_err());
        assert_eq!(filter_level(lines, None).unwrap().len(), 5);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("gateway.log");
        std::fs::write(&p, "x".repeat(100)).unwrap();
        rotate_log(&p, 1000);
        assert!(p.exists());
        rotate_log(&p, 50);
        assert!(!p.exists() && d.path().join("gateway.log.1").exists());
    }

    #[test]
    fn update_mentions_version() {
        assert!(update_cmd(false)
            .unwrap()
            .contains(env!("CARGO_PKG_VERSION")));
    }
}
