//! Operational commands: `status`, `logs`, `stop`, plus AWS identity/Bedrock doctor probes.
use crate::backend::bedrock::creds::{self, Auth};
use crate::backend::bedrock::sigv4;
use crate::cli::{Check, Level};
use crate::config::Config;
use crate::types::{Block, Message};
use anyhow::{anyhow, bail, Context, Result};
use std::path::PathBuf;
use std::time::Duration;

// ---------------------------------------------------------------------------------------------
// gateway pid file

pub fn gateway_pid_file() -> PathBuf {
    crate::paths::home().join("gateway.pid")
}

/// RAII guard: writes the pid file on creation and removes it on drop.
pub struct PidGuard(PathBuf);

impl PidGuard {
    pub fn acquire() -> Result<Self> {
        let p = gateway_pid_file();
        if let Some(pid) = read_pid(&p) {
            if pid_alive(pid) && pid != std::process::id() {
                bail!("gateway already running (pid {pid}); `dev-team stop` first");
            }
        }
        crate::store::atomic_write(&p, std::process::id().to_string().as_bytes())?;
        Ok(PidGuard(p))
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn read_pid(p: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

pub fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Returns the pid of a live gateway, cleaning up a stale pid file.
pub fn gateway_running() -> Option<u32> {
    let p = gateway_pid_file();
    let pid = read_pid(&p)?;
    if pid_alive(pid) {
        Some(pid)
    } else {
        let _ = std::fs::remove_file(&p);
        None
    }
}

// ---------------------------------------------------------------------------------------------
// status

pub fn status_report(cfg: &Config) -> Result<String> {
    use std::fmt::Write;
    let mut o = String::new();
    writeln!(o, "home:      {}", crate::paths::home().display())?;
    writeln!(
        o,
        "backend:   {}  model: {}  approval: {}",
        cfg.backend,
        cfg.model.as_deref().unwrap_or("(default)"),
        cfg.approval_mode
    )?;
    match gateway_running() {
        Some(pid) => writeln!(o, "gateway:   running (pid {pid})")?,
        None => writeln!(o, "gateway:   not running")?,
    }
    let sessions = crate::store::sessions::SessionStore::default_location().list()?;
    writeln!(o, "sessions:  {}", sessions.len())?;
    for s in sessions.iter().take(3) {
        writeln!(
            o,
            "  {}  {}  {}",
            &s.id[..s.id.len().min(8)],
            s.agent,
            s.title
        )?;
    }
    let jobs = crate::cron::CronStore::default_location()
        .list()
        .map(|j| j.len())
        .unwrap_or(0);
    writeln!(o, "cron jobs: {jobs}")?;
    let dir = crate::paths::tasks_dir();
    let tasks = std::fs::read_dir(&dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .unwrap_or(0);
    writeln!(o, "tasks:     {tasks}")?;
    Ok(o)
}

// ---------------------------------------------------------------------------------------------
// logs

/// Last `n` lines of the audit log.
pub fn tail_lines(text: &str, n: usize) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

pub fn render_message(m: &Message) -> String {
    let mut parts = vec![];
    for b in m
        .content
        .iter()
        .filter(|b| !crate::types::is_harness_note(b))
    {
        match b {
            Block::Harness { .. } => {}
            Block::Text { text } => parts.push(text.clone()),
            Block::ToolUse { name, input, .. } => parts.push(format!("[tool {name} {input}]")),
            Block::ToolResult {
                content, is_error, ..
            } => {
                let c: String = content.chars().take(200).collect();
                parts.push(format!(
                    "[result{} {c}]",
                    if *is_error { " (error)" } else { "" }
                ))
            }
        }
    }
    format!("{:?}: {}", m.role, parts.join(" "))
}

pub fn logs_report(session: Option<&str>, n: usize) -> Result<String> {
    if let Some(prefix) = session {
        let st = crate::store::sessions::SessionStore::default_location();
        let id = st.resolve(prefix)?;
        let msgs = st.load(&id)?;
        let skip = msgs.len().saturating_sub(n);
        return Ok(msgs[skip..]
            .iter()
            .map(render_message)
            .collect::<Vec<_>>()
            .join("\n"))
        .map(|t| crate::redact::redact(&t));
    }
    let p = crate::paths::audit_log();
    match std::fs::read_to_string(&p) {
        Ok(t) => Ok(crate::redact::redact(&tail_lines(&t, n).join("\n"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

// ---------------------------------------------------------------------------------------------
// stop

/// SIGTERM the gateway, waiting up to ~3s for exit.
pub async fn stop_gateway() -> Result<String> {
    let Some(pid) = gateway_running() else {
        return Ok("gateway not running".into());
    };
    let st = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .context("run kill")?;
    if !st.success() {
        bail!("failed to signal pid {pid}");
    }
    for _ in 0..30 {
        if !pid_alive(pid) {
            let _ = std::fs::remove_file(gateway_pid_file());
            return Ok(format!("stopped gateway (pid {pid})"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(format!(
        "sent SIGTERM to gateway (pid {pid}); still shutting down"
    ))
}

// ---------------------------------------------------------------------------------------------
// doctor: STS identity + Bedrock control plane

fn tag(xml: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(r"<{name}>([^<]*)</{name}>")).ok()?;
    re.captures(xml).map(|c| c[1].to_string())
}

pub fn parse_caller_identity(xml: &str) -> Result<(String, String)> {
    let arn = tag(xml, "Arn").ok_or_else(|| anyhow!("no <Arn> in STS response"))?;
    let acct = tag(xml, "Account").unwrap_or_default();
    Ok((arn, acct))
}

/// Count and optionally match model ids in a `ListFoundationModels` response.
pub fn parse_models(json: &str) -> Result<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(json).context("invalid models JSON")?;
    Ok(v["modelSummaries"]
        .as_array()
        .ok_or_else(|| anyhow!("no modelSummaries"))?
        .iter()
        .filter_map(|m| m["modelId"].as_str().map(str::to_string))
        .collect())
}

fn split_base(base: &str) -> (String, String) {
    let host = base
        .split_once("://")
        .map(|x| x.1)
        .unwrap_or(base)
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    (base.trim_end_matches('/').to_string(), host)
}

#[allow(clippy::too_many_arguments)]
async fn signed_request(
    client: &reqwest::Client,
    auth: &Auth,
    method: &str,
    base: &str,
    path: &str,
    body: &[u8],
    region: &str,
    service: &str,
) -> Result<(u16, String)> {
    let (base, host) = split_base(base);
    let url = format!("{base}{path}");
    let mut rb = if method == "POST" {
        client
            .post(&url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.to_vec())
    } else {
        client.get(&url)
    };
    match auth {
        Auth::Bearer(t) => rb = rb.bearer_auth(t),
        Auth::Sigv4(c) => {
            let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
            let hs = sigv4::sign(
                &sigv4::SignParams {
                    method,
                    host: &host,
                    path,
                    query: &[],
                    headers: if method == "POST" {
                        &[("content-type", "application/x-www-form-urlencoded")][..]
                    } else {
                        &[][..]
                    },
                    body,
                    region,
                    service,
                    amz_date: &amz_date,
                },
                c,
            );
            for (k, v) in hs {
                rb = rb.header(k, v);
            }
        }
    }
    let resp = rb.send().await?;
    let s = resp.status().as_u16();
    Ok((s, resp.text().await.unwrap_or_default()))
}

/// STS caller identity and Bedrock model-access probes. Endpoints are overridable via
/// `DEV_TEAM_STS_ENDPOINT` / `DEV_TEAM_BEDROCK_CONTROL_ENDPOINT` (tests, VPC endpoints).
pub async fn identity_checks(
    cfg: &Config,
    region: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Check> {
    let lvl = if cfg.backend == "bedrock" {
        Level::Fail
    } else {
        Level::Warn
    };
    let mk = |level, name: &str, detail: String| Check {
        level,
        name: name.into(),
        detail,
    };
    let mut v = vec![];
    let resolved = match creds::from_env_with(env) {
        Some(r) => Ok(r),
        None if cfg.profile.is_some() || env("AWS_PROFILE").is_some() => {
            let p = cfg.profile.clone().or_else(|| env("AWS_PROFILE"));
            creds::from_aws_cli(p.as_deref()).await
        }
        None => Err(anyhow!("no credentials")),
    };
    let Ok(r) = resolved else {
        v.push(mk(
            Level::Warn,
            "sts identity",
            "skipped: no resolvable credentials".into(),
        ));
        return v;
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap_or_default();
    // STS
    match &r.auth {
        Auth::Bearer(_) => v.push(mk(
            Level::Warn,
            "sts identity",
            "skipped: Bedrock bearer tokens cannot call STS".into(),
        )),
        auth => {
            let base = env("DEV_TEAM_STS_ENDPOINT")
                .unwrap_or_else(|| format!("https://sts.{region}.amazonaws.com"));
            let body = b"Action=GetCallerIdentity&Version=2011-06-15";
            match signed_request(&client, auth, "POST", &base, "/", body, region, "sts").await {
                Ok((200, t)) => match parse_caller_identity(&t) {
                    Ok((arn, acct)) => v.push(mk(
                        Level::Ok,
                        "sts identity",
                        format!("{arn} (account {acct})"),
                    )),
                    Err(e) => v.push(mk(lvl, "sts identity", e.to_string())),
                },
                Ok((s, t)) => v.push(mk(
                    lvl,
                    "sts identity",
                    format!(
                        "GetCallerIdentity HTTP {s}: {}; credentials invalid or expired (`aws sso login`?)",
                        t.chars().take(160).collect::<String>()
                    ),
                )),
                Err(e) => v.push(mk(lvl, "sts identity", format!("request failed: {e}"))),
            }
        }
    }
    // Bedrock control plane: model access
    let base = env("DEV_TEAM_BEDROCK_CONTROL_ENDPOINT")
        .unwrap_or_else(|| format!("https://bedrock.{region}.amazonaws.com"));
    match signed_request(
        &client,
        &r.auth,
        "GET",
        &base,
        "/foundation-models",
        b"",
        region,
        "bedrock",
    )
    .await
    {
        Ok((200, t)) => match parse_models(&t) {
            Ok(ids) => {
                let want = cfg.model.as_deref().unwrap_or("");
                let bare = want.rsplit_once('.').map(|x| x.1).unwrap_or(want);
                let detail = if !want.is_empty() && !ids.iter().any(|i| i == want || i == bare) {
                    // Inference profiles (us.*) are not foundation-model ids; informational only.
                    format!("{} models listed; `{want}` not among foundation models (ok for inference profiles)", ids.len())
                } else {
                    format!("{} foundation models listed", ids.len())
                };
                v.push(mk(Level::Ok, "bedrock models", detail));
            }
            Err(e) => v.push(mk(lvl, "bedrock models", e.to_string())),
        },
        Ok((s, t)) => v.push(mk(
            lvl,
            "bedrock models",
            format!(
                "ListFoundationModels HTTP {s}: {}; check IAM bedrock:ListFoundationModels",
                t.chars().take(160).collect::<String>()
            ),
        )),
        Err(e) => v.push(mk(lvl, "bedrock models", format!("request failed: {e}"))),
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve(routes: Vec<(u16, String)>) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            for (st, body) in routes {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let _ = s.read(&mut buf).await;
                let r = format!(
                    "HTTP/1.1 {st} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    fn env_with(sts: String, ctl: String) -> impl Fn(&str) -> Option<String> {
        move |k| match k {
            "AWS_ACCESS_KEY_ID" => Some("AK".into()),
            "AWS_SECRET_ACCESS_KEY" => Some("SK".into()),
            "DEV_TEAM_STS_ENDPOINT" => Some(sts.clone()),
            "DEV_TEAM_BEDROCK_CONTROL_ENDPOINT" => Some(ctl.clone()),
            _ => None,
        }
    }

    #[test]
    fn parses_identity_and_models() {
        let x = "<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>arn:aws:iam::1:user/k</Arn><Account>1</Account></GetCallerIdentityResult></GetCallerIdentityResponse>";
        assert_eq!(
            parse_caller_identity(x).unwrap(),
            ("arn:aws:iam::1:user/k".into(), "1".into())
        );
        assert!(parse_caller_identity("<x/>").is_err());
        let m = parse_models(r#"{"modelSummaries":[{"modelId":"a"},{"modelId":"b"}]}"#).unwrap();
        assert_eq!(m, vec!["a", "b"]);
    }

    #[test]
    fn tail() {
        assert_eq!(tail_lines("a\n\nb\nc\n", 2), vec!["b", "c"]);
        assert_eq!(tail_lines("", 5).len(), 0);
    }

    #[tokio::test]
    async fn identity_ok() {
        let sts = serve(vec![(
            200,
            "<Arn>arn:aws:iam::9:role/x</Arn><Account>9</Account>".into(),
        )])
        .await;
        let ctl = serve(vec![(
            200,
            r#"{"modelSummaries":[{"modelId":"m"}]}"#.into(),
        )])
        .await;
        let cfg = Config::default();
        let v = identity_checks(&cfg, "us-east-1", &env_with(sts, ctl)).await;
        assert_eq!(v.len(), 2);
        assert!(v[0].level == Level::Ok && v[0].detail.contains("role/x"));
        assert!(v[1].level == Level::Ok && v[1].detail.contains("1 foundation"));
    }

    #[tokio::test]
    async fn identity_denied_fails_for_bedrock_backend() {
        let sts = serve(vec![(403, "ExpiredToken".into())]).await;
        let ctl = serve(vec![(403, "denied".into())]).await;
        let cfg = Config {
            backend: "bedrock".into(),
            ..Default::default()
        };
        let v = identity_checks(&cfg, "us-east-1", &env_with(sts, ctl)).await;
        assert!(v.iter().all(|c| c.level == Level::Fail));
        assert!(v[0].detail.contains("403"));
    }

    #[tokio::test]
    async fn bearer_skips_sts_and_no_creds_skips() {
        let ctl = serve(vec![(200, r#"{"modelSummaries":[]}"#.into())]).await;
        let env = move |k: &str| match k {
            "AWS_BEARER_TOKEN_BEDROCK" => Some("t".into()),
            "DEV_TEAM_BEDROCK_CONTROL_ENDPOINT" => Some(ctl.clone()),
            _ => None,
        };
        let v = identity_checks(&Config::default(), "r", &env).await;
        assert_eq!(v[0].level, Level::Warn);
        assert_eq!(v[1].level, Level::Ok);
        let v = identity_checks(&Config::default(), "r", &|_| None).await;
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].level, Level::Warn);
    }
}
