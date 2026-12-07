//! Connections: OAuth 2.1 (PKCE, loopback callback, dynamic client registration) for HTTP MCP
//! servers, plus an OS-keychain-backed secret store.
//!
//! Layout: non-secret connection metadata lives in `<home>/connections.json`; tokens and client
//! secrets live in the secret store (macOS `security`, Linux `secret-tool`, or a 0600 file
//! `<home>/secrets.json`) as one JSON blob per connection under the key `connection:<name>`.
//! `mcp_client` calls [`bearer_for`] when it opens an HTTP server and adds the `Authorization`
//! header unless the config already sets one.
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SERVICE: &str = "dev-team";

// ------------------------------------------------------------------------------------------------
// Secret store
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum SecretBackend {
    /// macOS `security` (or a stand-in executable).
    MacKeychain { cmd: String },
    /// libsecret `secret-tool` (or a stand-in executable).
    SecretTool { cmd: String },
    /// JSON map in a file, mode 0600.
    File { path: PathBuf },
}

#[derive(Debug, Clone)]
pub struct SecretStore {
    primary: SecretBackend,
    /// Used when the primary fails (write) or has no entry (read).
    fallback: Option<PathBuf>,
}

fn on_path(cmd: &str) -> bool {
    if cmd.contains('/') {
        return Path::new(cmd).exists();
    }
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

impl SecretStore {
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            primary: SecretBackend::File { path: path.into() },
            fallback: None,
        }
    }

    pub fn with_backend(primary: SecretBackend, fallback: Option<PathBuf>) -> Self {
        Self { primary, fallback }
    }

    pub fn secrets_file() -> PathBuf {
        crate::paths::home().join("secrets.json")
    }

    /// `DEV_TEAM_SECRETS=file|keychain|secret-tool|auto` (default auto).
    pub fn default_store() -> Self {
        let file = Self::secrets_file();
        let mode = std::env::var("DEV_TEAM_SECRETS").unwrap_or_else(|_| "auto".into());
        let primary = match mode.as_str() {
            "file" => return Self::file(file),
            "keychain" => SecretBackend::MacKeychain {
                cmd: "security".into(),
            },
            "secret-tool" => SecretBackend::SecretTool {
                cmd: "secret-tool".into(),
            },
            _ if cfg!(target_os = "macos") && on_path("security") => SecretBackend::MacKeychain {
                cmd: "security".into(),
            },
            _ if cfg!(target_os = "linux") && on_path("secret-tool") => SecretBackend::SecretTool {
                cmd: "secret-tool".into(),
            },
            _ => return Self::file(file),
        };
        Self {
            primary,
            fallback: Some(file),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self.primary {
            SecretBackend::MacKeychain { .. } => "macos-keychain",
            SecretBackend::SecretTool { .. } => "secret-service",
            SecretBackend::File { .. } => "file",
        }
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        match backend_get(&self.primary, key) {
            Ok(Some(v)) => return Ok(Some(v)),
            Ok(None) => {}
            Err(e) if self.fallback.is_none() => return Err(e),
            Err(_) => {}
        }
        match &self.fallback {
            Some(p) => file_get(p, key),
            None => Ok(None),
        }
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        match backend_set(&self.primary, key, value) {
            Ok(()) => {
                // Do not leave a stale copy in the fallback file.
                if let Some(p) = &self.fallback {
                    let _ = file_del(p, key);
                }
                Ok(())
            }
            Err(e) => match &self.fallback {
                Some(p) => {
                    tracing::warn!("keychain write failed ({e:#}); using {}", p.display());
                    file_set(p, key, value)
                }
                None => Err(e),
            },
        }
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        let r = backend_del(&self.primary, key);
        if let Some(p) = &self.fallback {
            file_del(p, key)?;
        }
        r
    }
}

fn run_cmd_out(cmd: &str, args: &[&str], stdin: Option<&str>) -> Result<(i32, String, String)> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut c = Command::new(cmd);
    c.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().with_context(|| format!("spawning {cmd}"))?;
    if let Some(s) = stdin {
        if let Some(mut i) = child.stdin.take() {
            i.write_all(s.as_bytes())?;
        }
    }
    let o = child.wait_with_output()?;
    Ok((
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    ))
}

fn backend_get(b: &SecretBackend, key: &str) -> Result<Option<String>> {
    match b {
        SecretBackend::File { path } => file_get(path, key),
        SecretBackend::MacKeychain { cmd } => {
            let (code, out, err) = run_cmd_out(
                cmd,
                &["find-generic-password", "-s", SERVICE, "-a", key, "-w"],
                None,
            )?;
            match code {
                0 => Ok(Some(out.trim_end_matches('\n').to_string())),
                44 => Ok(None), // errSecItemNotFound
                _ => bail!(
                    "security find-generic-password failed ({code}): {}",
                    err.trim()
                ),
            }
        }
        SecretBackend::SecretTool { cmd } => {
            let (code, out, err) =
                run_cmd_out(cmd, &["lookup", "service", SERVICE, "account", key], None)?;
            if code == 0 && !out.is_empty() {
                Ok(Some(out))
            } else if code == 0 || (code == 1 && err.trim().is_empty()) {
                Ok(None)
            } else {
                bail!("secret-tool lookup failed ({code}): {}", err.trim())
            }
        }
    }
}

fn backend_set(b: &SecretBackend, key: &str, value: &str) -> Result<()> {
    match b {
        SecretBackend::File { path } => file_set(path, key, value),
        SecretBackend::MacKeychain { cmd } => {
            // The secret must never appear in argv (visible to every local user via `ps`).
            // `security -i` reads its commands from stdin; the value goes in as hex (`-X`).
            let hex: String = value.bytes().map(|b| format!("{b:02x}")).collect();
            let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
            let line = format!(
                "add-generic-password -U -s {} -a {} -X {hex}\n",
                q(SERVICE),
                q(key)
            );
            let (code, _, err) = run_cmd_out(cmd, &["-i"], Some(&line))?;
            if code != 0 {
                bail!(
                    "security add-generic-password failed ({code}): {}",
                    err.trim()
                );
            }
            Ok(())
        }
        SecretBackend::SecretTool { cmd } => {
            let (code, _, err) = run_cmd_out(
                cmd,
                &[
                    "store",
                    "--label=dev-team",
                    "service",
                    SERVICE,
                    "account",
                    key,
                ],
                Some(value),
            )?;
            if code != 0 {
                bail!("secret-tool store failed ({code}): {}", err.trim());
            }
            Ok(())
        }
    }
}

fn backend_del(b: &SecretBackend, key: &str) -> Result<()> {
    match b {
        SecretBackend::File { path } => file_del(path, key),
        SecretBackend::MacKeychain { cmd } => {
            let (code, _, err) = run_cmd_out(
                cmd,
                &["delete-generic-password", "-s", SERVICE, "-a", key],
                None,
            )?;
            if code != 0 && code != 44 {
                bail!(
                    "security delete-generic-password failed ({code}): {}",
                    err.trim()
                );
            }
            Ok(())
        }
        SecretBackend::SecretTool { cmd } => {
            let (code, _, err) =
                run_cmd_out(cmd, &["clear", "service", SERVICE, "account", key], None)?;
            if code != 0 && !err.trim().is_empty() {
                bail!("secret-tool clear failed ({code}): {}", err.trim());
            }
            Ok(())
        }
    }
}

fn file_read(path: &Path) -> Result<BTreeMap<String, String>> {
    match std::fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => Ok(Default::default()),
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write `data` to `path` atomically, owner-only (0600) from the first byte.
fn file_get(path: &Path, key: &str) -> Result<Option<String>> {
    Ok(file_read(path)?.remove(key))
}

fn file_set(path: &Path, key: &str, value: &str) -> Result<()> {
    let mut m = file_read(path)?;
    m.insert(key.to_string(), value.to_string());
    crate::filemode::write_private_atomic(path, serde_json::to_string_pretty(&m)?.as_bytes())?;
    Ok(())
}

fn file_del(path: &Path, key: &str) -> Result<()> {
    let mut m = file_read(path)?;
    if m.remove(key).is_some() {
        crate::filemode::write_private_atomic(path, serde_json::to_string_pretty(&m)?.as_bytes())?;
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// Connection records
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Connection {
    pub url: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
    /// Unix seconds the access token expires; 0 = unknown/never.
    #[serde(default)]
    pub expires_at: u64,
    pub connected_at: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Tokens {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
}

pub fn connections_file() -> PathBuf {
    crate::paths::home().join("connections.json")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn secret_key(name: &str) -> String {
    format!("connection:{name}")
}

pub fn load_connections(path: &Path) -> BTreeMap<String, Connection> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_connections(path: &Path, m: &BTreeMap<String, Connection>) -> Result<()> {
    crate::filemode::write_private_atomic(path, serde_json::to_string_pretty(m)?.as_bytes())?;
    Ok(())
}

fn load_tokens(store: &SecretStore, name: &str) -> Result<Option<Tokens>> {
    Ok(match store.get(&secret_key(name))? {
        Some(s) => Some(serde_json::from_str(&s).context("stored token blob is corrupt")?),
        None => None,
    })
}

fn save_tokens(store: &SecretStore, name: &str, t: &Tokens) -> Result<()> {
    store.set(&secret_key(name), &serde_json::to_string(t)?)
}

// ------------------------------------------------------------------------------------------------
// OAuth plumbing
// ------------------------------------------------------------------------------------------------

fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

pub fn pkce_challenge(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn random_token() -> String {
    // 2 UUIDv4 = 244 random bits -> 64 hex chars, within RFC 7636's 43..128.
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut u = reqwest::Url::parse("http://x/").unwrap();
    {
        let mut q = u.query_pairs_mut();
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
    }
    u.query().unwrap_or("").to_string()
}

fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn get_json(c: &reqwest::Client, url: &str) -> Option<Value> {
    let r = c
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json::<Value>().await.ok()
}

#[derive(Debug, Clone)]
pub struct Discovery {
    pub issuer: String,
    pub resource: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub scopes: Option<String>,
}

fn origin_of(u: &reqwest::Url) -> String {
    let mut s = format!("{}://{}", u.scheme(), u.host_str().unwrap_or(""));
    if let Some(p) = u.port() {
        s.push_str(&format!(":{p}"));
    }
    s
}

/// RFC 9728 protected-resource metadata, then RFC 8414 / OIDC authorization-server metadata,
/// falling back to the MCP default endpoints (`/authorize`, `/token`, `/register`).
pub async fn discover(server_url: &str) -> Result<Discovery> {
    let c = http_client()?;
    let u = reqwest::Url::parse(server_url).context("invalid server url")?;
    if let Err(e) = crate::governance::effective().check_url(server_url) {
        anyhow::bail!("egress policy: {e}");
    }
    let origin = origin_of(&u);
    let path = u.path().trim_end_matches('/').to_string();

    let mut prm_urls = Vec::new();
    if !path.is_empty() {
        prm_urls.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    prm_urls.push(format!("{origin}/.well-known/oauth-protected-resource"));
    let mut issuer = origin.clone();
    let mut resource = server_url.to_string();
    let mut scopes = None;
    for p in prm_urls {
        if let Some(v) = get_json(&c, &p).await {
            if let Some(a) = v["authorization_servers"][0].as_str() {
                issuer = a.trim_end_matches('/').to_string();
            }
            if let Some(r) = v["resource"].as_str() {
                resource = r.to_string();
            }
            scopes = v["scopes_supported"].as_array().map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            break;
        }
    }
    let iu = reqwest::Url::parse(&issuer).context("invalid issuer url")?;
    let ipath = iu.path().trim_end_matches('/').to_string();
    let io = origin_of(&iu);
    let mut cands = vec![format!(
        "{io}/.well-known/oauth-authorization-server{ipath}"
    )];
    if !ipath.is_empty() {
        cands.push(format!("{io}/.well-known/oauth-authorization-server"));
    }
    cands.push(format!("{io}/.well-known/openid-configuration{ipath}"));
    cands.push(format!("{issuer}/.well-known/openid-configuration"));
    for m in cands {
        if let Some(v) = get_json(&c, &m).await {
            if let (Some(a), Some(t)) = (
                v["authorization_endpoint"].as_str(),
                v["token_endpoint"].as_str(),
            ) {
                if let Some(methods) = v["code_challenge_methods_supported"].as_array() {
                    if !methods.iter().any(|m| m == "S256") {
                        bail!("authorization server does not support PKCE S256");
                    }
                }
                return Ok(Discovery {
                    issuer,
                    resource,
                    authorization_endpoint: a.to_string(),
                    token_endpoint: t.to_string(),
                    registration_endpoint: v["registration_endpoint"].as_str().map(str::to_string),
                    scopes,
                });
            }
        }
    }
    Ok(Discovery {
        authorization_endpoint: format!("{origin}/authorize"),
        token_endpoint: format!("{origin}/token"),
        registration_endpoint: Some(format!("{origin}/register")),
        issuer,
        resource,
        scopes,
    })
}

async fn register_client(c: &reqwest::Client, endpoint: &str, redirect: &str) -> Result<String> {
    let r = c
        .post(endpoint)
        .json(&json!({
            "client_name": "dev-team",
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
        .send()
        .await
        .context("dynamic client registration request failed")?;
    let st = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if !st.is_success() {
        bail!("dynamic client registration refused (HTTP {st}); pass --client-id");
    }
    v["client_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("registration reply had no client_id"))
}

struct TokenReply {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
    scope: Option<String>,
}

async fn token_request(
    c: &reqwest::Client,
    endpoint: &str,
    pairs: &[(&str, &str)],
) -> Result<TokenReply> {
    let r = c
        .post(endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(form_encode(pairs))
        .send()
        .await
        .context("token request failed")?;
    let st = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if !st.is_success() {
        let e = v["error"].as_str().unwrap_or("unknown_error");
        let d = v["error_description"].as_str().unwrap_or("");
        bail!("token endpoint answered HTTP {st}: {e} {d}");
    }
    let access = v["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("token reply had no access_token"))?;
    Ok(TokenReply {
        access_token: access.to_string(),
        refresh_token: v["refresh_token"].as_str().map(str::to_string),
        expires_at: v["expires_in"].as_u64().map(|s| now() + s).unwrap_or(0),
        scope: v["scope"].as_str().map(str::to_string),
    })
}

#[derive(Debug)]
pub struct Callback {
    pub code: String,
}

/// Parse the request line of a loopback callback and validate it.
fn parse_callback(request_line: &str, expect_state: &str) -> Result<Callback, String> {
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let u = reqwest::Url::parse(&format!("http://127.0.0.1{target}")).map_err(|e| e.to_string())?;
    if u.path() != "/callback" {
        return Err("not the callback path".into());
    }
    let q: BTreeMap<String, String> = u.query_pairs().into_owned().collect();
    if let Some(e) = q.get("error") {
        let d = q.get("error_description").cloned().unwrap_or_default();
        return Err(format!("provider denied the request: {e} {d}"));
    }
    if q.get("state").map(String::as_str) != Some(expect_state) {
        return Err("state mismatch".into());
    }
    match q.get("code") {
        Some(c) if !c.is_empty() => Ok(Callback { code: c.clone() }),
        _ => Err("callback had no code".into()),
    }
}

/// Serve the loopback listener until a valid callback arrives (or `wait` elapses).
async fn await_callback(
    listener: tokio::net::TcpListener,
    state: &str,
    wait: Duration,
) -> Result<Callback> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fut = async {
        loop {
            let (mut sock, _) = listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let n = match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
                Ok(Ok(n)) => n,
                _ => continue,
            };
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let line = req.lines().next().unwrap_or("").to_string();
            let res = parse_callback(&line, state);
            let (status, msg) = match &res {
                Ok(_) => (
                    "200 OK",
                    "dev-team: connected. You can close this tab.".to_string(),
                ),
                Err(e) if e == "not the callback path" => ("404 Not Found", "not found".into()),
                Err(e) => ("400 Bad Request", format!("dev-team: {e}")),
            };
            let body = format!("<!doctype html><title>dev-team</title><p>{msg}</p>");
            let _ = sock
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
            let _ = sock.shutdown().await;
            match res {
                Ok(cb) => return Ok::<Callback, anyhow::Error>(cb),
                Err(e) if e == "not the callback path" || e == "state mismatch" => continue,
                Err(e) => bail!(e),
            }
        }
    };
    match tokio::time::timeout(wait, fut).await {
        Ok(r) => r,
        Err(_) => bail!("timed out waiting for the browser sign-in"),
    }
}

pub struct LoginOpts {
    pub name: String,
    pub url: String,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
    pub wait: Duration,
}

/// Full PKCE authorization-code flow. `open` receives the authorization URL (launch a browser,
/// print it, or — in tests — hit the redirect URI directly).
pub async fn login(
    opts: &LoginOpts,
    store: &SecretStore,
    conn_file: &Path,
    open: &(dyn Fn(&str) + Send + Sync),
) -> Result<Connection> {
    let c = http_client()?;
    let d = discover(&opts.url).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");

    let client_id = match &opts.client_id {
        Some(id) => id.clone(),
        None => match &d.registration_endpoint {
            Some(ep) => register_client(&c, ep, &redirect).await?,
            None => bail!("server has no dynamic client registration; pass --client-id"),
        },
    };
    let scope = opts
        .scope
        .clone()
        .or(d.scopes.clone())
        .filter(|s| !s.is_empty());
    let verifier = random_token();
    let state = random_token();

    let mut au =
        reqwest::Url::parse(&d.authorization_endpoint).context("bad authorization endpoint")?;
    {
        let mut q = au.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &d.resource);
        if let Some(s) = &scope {
            q.append_pair("scope", s);
        }
    }
    open(au.as_str());
    let cb = await_callback(listener, &state, opts.wait).await?;

    let mut pairs = vec![
        ("grant_type", "authorization_code"),
        ("code", cb.code.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("client_id", client_id.as_str()),
        ("code_verifier", verifier.as_str()),
        ("resource", d.resource.as_str()),
    ];
    if let Some(s) = &opts.client_secret {
        pairs.push(("client_secret", s));
    }
    let t = token_request(&c, &d.token_endpoint, &pairs).await?;

    save_tokens(
        store,
        &opts.name,
        &Tokens {
            access_token: t.access_token,
            refresh_token: t.refresh_token,
            client_secret: opts.client_secret.clone(),
        },
    )?;
    let conn = Connection {
        url: opts.url.clone(),
        authorization_endpoint: d.authorization_endpoint,
        token_endpoint: d.token_endpoint,
        client_id,
        scope: t.scope.or(scope),
        resource: Some(d.resource),
        expires_at: t.expires_at,
        connected_at: now(),
    };
    let mut all = load_connections(conn_file);
    all.insert(opts.name.clone(), conn.clone());
    save_connections(conn_file, &all)?;
    Ok(conn)
}

/// Refresh the stored access token; returns the new one.
pub async fn refresh(name: &str, store: &SecretStore, conn_file: &Path) -> Result<String> {
    let mut all = load_connections(conn_file);
    let conn = all
        .get(name)
        .cloned()
        .ok_or_else(|| anyhow!("no connection named {name}"))?;
    let mut tokens =
        load_tokens(store, name)?.ok_or_else(|| anyhow!("no stored tokens for {name}"))?;
    let rt = tokens.refresh_token.clone().ok_or_else(|| {
        anyhow!("{name} has no refresh token; run `connections connect {name}` again")
    })?;
    let mut pairs = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", rt.as_str()),
        ("client_id", conn.client_id.as_str()),
    ];
    if let Some(r) = &conn.resource {
        pairs.push(("resource", r));
    }
    if let Some(s) = &tokens.client_secret {
        pairs.push(("client_secret", s));
    }
    let t = token_request(&http_client()?, &conn.token_endpoint, &pairs).await?;
    tokens.access_token = t.access_token.clone();
    if t.refresh_token.is_some() {
        tokens.refresh_token = t.refresh_token;
    }
    save_tokens(store, name, &tokens)?;
    if let Some(c) = all.get_mut(name) {
        c.expires_at = t.expires_at;
    }
    save_connections(conn_file, &all)?;
    Ok(t.access_token)
}

pub fn disconnect(name: &str, store: &SecretStore, conn_file: &Path) -> Result<bool> {
    let mut all = load_connections(conn_file);
    let had = all.remove(name).is_some();
    if had {
        save_connections(conn_file, &all)?;
    }
    store.delete(&secret_key(name))?;
    Ok(had)
}

/// Bearer token for an HTTP MCP server, refreshed when within a minute of expiry.
/// `None` when the server has no connection (or the URL no longer matches it).
pub async fn bearer_for_in(
    name: &str,
    url: &str,
    store: &SecretStore,
    conn_file: &Path,
) -> Option<String> {
    let all = load_connections(conn_file);
    let conn = all.get(name)?;
    if conn.url != url {
        return None;
    }
    let tokens = match load_tokens(store, name) {
        Ok(Some(t)) => t,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("connection {name}: {e:#}");
            return None;
        }
    };
    let stale = conn.expires_at != 0 && conn.expires_at <= now() + 60;
    if stale && tokens.refresh_token.is_some() {
        match refresh(name, store, conn_file).await {
            Ok(t) => return Some(t),
            Err(e) => tracing::warn!("connection {name}: refresh failed: {e:#}"),
        }
    }
    (!tokens.access_token.is_empty()).then_some(tokens.access_token)
}

pub async fn bearer_for(name: &str, url: &str) -> Option<String> {
    let f = connections_file();
    if !f.exists() {
        return None;
    }
    bearer_for_in(name, url, &SecretStore::default_store(), &f).await
}

// ------------------------------------------------------------------------------------------------
// CLI
// ------------------------------------------------------------------------------------------------

#[derive(clap::Subcommand, Debug, Clone)]
pub enum ConnectionsCmd {
    /// List connections and token state.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Sign in to an HTTP MCP server with OAuth (PKCE + loopback callback).
    Connect {
        /// MCP server name (from config) or a label when --url is given.
        name: String,
        #[arg(long)]
        url: Option<String>,
        /// Pre-registered OAuth client id (skips dynamic registration).
        #[arg(long)]
        client_id: Option<String>,
        /// Client secret for a confidential pre-registered app (stored in the keychain).
        #[arg(long, env = "DEV_TEAM_OAUTH_CLIENT_SECRET", hide_env_values = true)]
        client_secret: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        /// Print the URL instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Seconds to wait for the sign-in.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// List the known vendors (slug, MCP url, whether you must register your own OAuth app).
    Catalog {
        /// Include allowlist-only vendors.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check a connection with its stored token: initialize + tools/list (never calls a tool).
    Test { name: String },
    /// Force a token refresh.
    Refresh { name: String },
    /// Forget a connection and delete its stored secrets.
    Disconnect { name: String },
    /// Which secret backend is in use.
    Backend,
    /// Operator-registered OAuth apps (id in config, secret in the vault).
    #[command(subcommand)]
    Client(ClientCmd),
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum ClientCmd {
    /// Store a vendor's OAuth client: id in `connections.oauth_clients.<slug>.client_id`,
    /// secret in the vault as `CONNECTIONS_<SLUG>_CLIENT_SECRET`.
    Set {
        slug: String,
        #[arg(long)]
        client_id: String,
        /// Read the client secret from stdin (one line).
        #[arg(long)]
        secret_stdin: bool,
    },
    /// Show the configured client id and whether a secret is stored (never prints it).
    Show { slug: String },
}

/// `GITHUB`, `GOOGLE_DRIVE`: a connection slug as it appears in env and vault names.
pub fn slug_upper(slug: &str) -> String {
    slug.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Vault name of a vendor's OAuth client secret.
pub fn client_secret_vault_name(slug: &str) -> String {
    format!("CONNECTIONS_{}_CLIENT_SECRET", slug_upper(slug))
}

/// Operator-registered OAuth client for `slug`. Precedence: explicit flags, then the
/// `DEV_TEAM_CONNECTIONS_<SLUG>_CLIENT_ID/_SECRET` env pair, then config
/// `connections.oauth_clients.<slug>.client_id` and the vault secret.
pub fn resolve_oauth_client(
    slug: &str,
    flag_id: Option<String>,
    flag_secret: Option<String>,
    env: &dyn Fn(&str) -> Option<String>,
    config_id: Option<String>,
    vault_secret: &dyn Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>) {
    let nz = |v: Option<String>| v.filter(|x| !x.is_empty());
    let up = slug_upper(slug);
    let id = nz(flag_id)
        .or_else(|| nz(env(&format!("DEV_TEAM_CONNECTIONS_{up}_CLIENT_ID"))))
        .or_else(|| nz(config_id));
    let secret = nz(flag_secret)
        .or_else(|| nz(env(&format!("DEV_TEAM_CONNECTIONS_{up}_CLIENT_SECRET"))))
        .or_else(|| {
            id.as_ref()
                .and_then(|_| nz(vault_secret(&client_secret_vault_name(slug))))
        });
    (id, secret)
}

/// `connections.oauth_clients.<slug>.client_id` from the user (and local) config files.
pub fn configured_client_id(slug: &str) -> Option<String> {
    for f in [
        crate::config_layers::local_file(),
        crate::paths::config_file(),
    ] {
        let Ok(t) = crate::config_layers::read_user_table(&f) else {
            continue;
        };
        let id = t
            .get("connections")
            .and_then(|c| c.get("oauth_clients"))
            .and_then(|c| c.get(slug))
            .and_then(|c| c.get("client_id"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty());
        if let Some(id) = id {
            return Some(id.to_string());
        }
    }
    None
}

/// Redirect URI an operator must register for `slug`'s OAuth app.
pub fn redirect_uri_for(slug: &str) -> String {
    match crate::connections_catalog::find(slug) {
        Some(v) if v.redirect_port != 0 => format!(
            "http://{}:{}/callback",
            if v.redirect_host.is_empty() {
                "127.0.0.1"
            } else {
                &v.redirect_host
            },
            v.redirect_port
        ),
        _ => "http://127.0.0.1:<port>/callback".to_string(),
    }
}

/// `connections client set`: client id into config, secret into the vault.
pub fn set_oauth_client(
    cfg_file: &Path,
    vault: &crate::secrets::Vault,
    slug: &str,
    client_id: &str,
    secret: Option<&str>,
) -> Result<()> {
    if slug.is_empty() || slug.contains('.') {
        bail!("invalid connection slug `{slug}`");
    }
    crate::config_layers::set_key(
        cfg_file,
        &format!("connections.oauth_clients.{slug}.client_id"),
        client_id,
    )?;
    if let Some(sec) = secret {
        vault.set(&client_secret_vault_name(slug), sec)?;
    }
    Ok(())
}

fn open_browser(url: &str) {
    println!("Open this URL to sign in:\n  {url}");
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub async fn run_cmd(cmd: ConnectionsCmd, cfg: &crate::config::Config) -> Result<()> {
    run_cmd_in(cmd, cfg, &SecretStore::default_store(), &connections_file()).await
}

pub async fn run_cmd_in(
    cmd: ConnectionsCmd,
    cfg: &crate::config::Config,
    store: &SecretStore,
    file: &Path,
) -> Result<()> {
    match cmd {
        ConnectionsCmd::Backend => println!("{}", store.backend_name()),
        ConnectionsCmd::Client(ClientCmd::Set {
            slug,
            client_id,
            secret_stdin,
        }) => {
            let secret = if secret_stdin {
                let mut l = String::new();
                std::io::stdin().read_line(&mut l)?;
                let l = l.trim_end_matches(['\n', '\r']).to_string();
                if l.is_empty() {
                    bail!("no secret on stdin");
                }
                Some(l)
            } else {
                None
            };
            set_oauth_client(
                &crate::paths::config_file(),
                &crate::secrets::Vault::default_vault(),
                &slug,
                &client_id,
                secret.as_deref(),
            )?;
            println!("saved OAuth client for {slug}");
            println!(
                "register this redirect URI with the vendor: {}",
                redirect_uri_for(&slug)
            );
            if secret.is_none() {
                println!(
                    "secret not stored; re-run with --secret-stdin, or set DEV_TEAM_CONNECTIONS_{}_CLIENT_SECRET",
                    slug_upper(&slug)
                );
            }
        }
        ConnectionsCmd::Client(ClientCmd::Show { slug }) => {
            let id = configured_client_id(&slug);
            let has = crate::secrets::Vault::default_vault()
                .get(&client_secret_vault_name(&slug))
                .ok()
                .flatten()
                .is_some();
            println!(
                "{slug}: client_id {} ; secret {}",
                id.as_deref().unwrap_or("(not set)"),
                if has { "stored in vault" } else { "not stored" }
            );
            println!("redirect URI: {}", redirect_uri_for(&slug));
        }
        ConnectionsCmd::List { json } => {
            let all = load_connections(file);
            let probe = crate::mcp_admin::read_probe_cache(&crate::paths::home());
            let cwd = std::env::current_dir().unwrap_or_default();
            let ctx = crate::mcp_client::Ctx::default_location();
            let specs = crate::mcp_client::load_specs(cfg, None, &cwd, &ctx.approvals).specs;
            let quarantined = |n: &str| {
                specs.iter().any(|s| {
                    s.name == n
                        && ctx
                            .quarantine
                            .is_excluded(n, &s.launch_hash(), cfg.mcp_quarantine_after)
                })
            };
            if json {
                let rows: Vec<Value> = all
                    .iter()
                    .map(|(n, c)| {
                        json!({"name": n, "url": c.url, "client_id": c.client_id,
                        "expires_at": c.expires_at, "state": state_of(c),
                        "health": crate::connections_catalog::health_of(n, &probe, quarantined(n))})
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if all.is_empty() {
                println!("no connections (try `dev-team connections connect <server>`)");
            } else {
                for (n, c) in &all {
                    println!(
                        "{n}\t{}\t{}\t{}",
                        state_of(c),
                        crate::connections_catalog::health_of(n, &probe, quarantined(n)),
                        c.url
                    );
                }
            }
        }
        ConnectionsCmd::Connect {
            name,
            url,
            client_id,
            client_secret,
            scope,
            no_browser,
            timeout,
        } => {
            let slug = crate::connections_catalog::find(&name)
                .map(|v| v.slug.clone())
                .unwrap_or_else(|| name.clone());
            let (client_id, client_secret) = resolve_oauth_client(
                &slug,
                client_id,
                client_secret,
                &|k| std::env::var(k).ok(),
                configured_client_id(&slug),
                &|n| crate::secrets::Vault::default_vault().get(n).ok().flatten(),
            );
            let configured = cfg
                .mcp_servers
                .get(&name)
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let plan = crate::connections_catalog::plan_connect(
                &name,
                url.as_deref(),
                scope.as_deref(),
                client_id.is_some(),
                configured.clone(),
            )?;
            for l in &plan.preamble {
                println!("{l}");
            }
            let url = plan.url.clone();
            let scope = plan.scope.clone();
            let opts = LoginOpts {
                name: name.clone(),
                url,
                client_id,
                client_secret,
                scope,
                wait: Duration::from_secs(timeout),
            };
            let conn = if no_browser {
                login(&opts, store, file, &|u| {
                    println!("Open this URL to sign in:\n  {u}")
                })
                .await?
            } else {
                login(&opts, store, file, &open_browser).await?
            };
            println!("connected {name} ({})", conn.url);
            // Make the server usable right away when config does not define it yet.
            if configured.is_none() {
                let cwd = std::env::current_dir().unwrap_or_default();
                let r = crate::mcp_admin::add_servers(
                    crate::mcp_admin::Place::Config,
                    vec![(
                        name.clone(),
                        crate::connections_catalog::config_entry(&conn.url),
                    )],
                    false,
                    &crate::paths::config_file(),
                    &crate::paths::home(),
                    &cwd,
                );
                match r {
                    Ok(_) => println!("added `{name}` to mcp_servers in config.toml"),
                    Err(e) => eprintln!("note: server not added to config: {e:#}"),
                }
            }
        }
        ConnectionsCmd::Catalog { all, json } => {
            print!("{}", crate::connections_catalog::render_catalog(all, json));
        }
        ConnectionsCmd::Test { name } => {
            let cwd = std::env::current_dir().unwrap_or_default();
            let tools = crate::connections_catalog::test_connection(&name, cfg, &cwd).await?;
            println!("{name}: answering, {} tools", tools.len());
            for t in tools {
                println!("  {t}");
            }
        }
        ConnectionsCmd::Refresh { name } => {
            refresh(&name, store, file).await?;
            println!("refreshed {name}");
        }
        ConnectionsCmd::Disconnect { name } => {
            if disconnect(&name, store, file)? {
                println!("disconnected {name}");
                for l in crate::connections_catalog::revoke_hint(&name) {
                    println!("{l}");
                }
            } else {
                println!("no connection named {name}");
            }
        }
    }
    Ok(())
}

fn state_of(c: &Connection) -> &'static str {
    if c.expires_at == 0 {
        "connected"
    } else if c.expires_at <= now() {
        "expired"
    } else {
        "connected"
    }
}

// ------------------------------------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn pkce_matches_rfc7636_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = random_token();
        assert!((43..=128).contains(&v.len()));
    }

    #[test]
    fn file_store_roundtrip_and_mode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s/secrets.json");
        let s = SecretStore::file(&p);
        assert_eq!(s.get("a").unwrap(), None);
        s.set("a", "1").unwrap();
        s.set("b", "two \"quoted\"").unwrap();
        assert_eq!(s.get("b").unwrap().as_deref(), Some("two \"quoted\""));
        s.delete("a").unwrap();
        assert_eq!(s.get("a").unwrap(), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    fn fake_security(dir: &Path, fail_add: bool) -> String {
        use std::os::unix::fs::PermissionsExt;
        let store = dir.join("kc");
        std::fs::create_dir_all(&store).unwrap();
        let script = dir.join("security");
        let add = if fail_add {
            "exit 1"
        } else {
            "printf %s \"$val\" > \"$f\""
        };
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
echo "$@" >> "{store}/argv.log"
if [ "$1" = "-i" ]; then read -r line; eval "set -- $line"; fi
sub="$1"; shift
acct=""; val=""
while [ $# -gt 0 ]; do
  case "$1" in -a) acct="$2"; shift;; -w) val="$2"; shift;; -X) val=$(printf %s "$2" | xxd -r -p); shift;; esac
  shift
done
f="{}/$(printf %s "$acct" | tr '/:' '__')"
case "$sub" in
  add-generic-password) {add};;
  find-generic-password) [ -f "$f" ] || exit 44; cat "$f"; echo;;
  delete-generic-password) [ -f "$f" ] || exit 44; rm "$f";;
esac
"#,
                store.display(),
                store = store.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.display().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn keychain_backend_via_fake_security() {
        let d = tempfile::tempdir().unwrap();
        let cmd = fake_security(d.path(), false);
        let fb = d.path().join("fallback.json");
        let s = SecretStore::with_backend(SecretBackend::MacKeychain { cmd }, Some(fb.clone()));
        assert_eq!(s.backend_name(), "macos-keychain");
        assert_eq!(s.get("connection:x").unwrap(), None);
        s.set("connection:x", "{\"v\":1,\"refresh_token\":\"SEKRET\"}")
            .unwrap();
        assert_eq!(
            s.get("connection:x").unwrap().as_deref(),
            Some("{\"v\":1,\"refresh_token\":\"SEKRET\"}")
        );
        let argv = std::fs::read_to_string(d.path().join("kc/argv.log")).unwrap();
        assert!(!argv.contains("SEKRET"), "secret leaked into argv: {argv}");
        assert!(!fb.exists(), "secret must not hit the fallback file");
        s.delete("connection:x").unwrap();
        assert_eq!(s.get("connection:x").unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn keychain_failure_falls_back_to_file() {
        let d = tempfile::tempdir().unwrap();
        let cmd = fake_security(d.path(), true);
        let fb = d.path().join("fallback.json");
        let s = SecretStore::with_backend(SecretBackend::MacKeychain { cmd }, Some(fb.clone()));
        s.set("k", "v").unwrap();
        assert!(fb.exists());
        assert_eq!(s.get("k").unwrap().as_deref(), Some("v"));
    }

    #[test]
    fn callback_parsing() {
        let ok = parse_callback("GET /callback?code=abc&state=S HTTP/1.1", "S").unwrap();
        assert_eq!(ok.code, "abc");
        assert_eq!(
            parse_callback("GET /callback?code=abc&state=X HTTP/1.1", "S").unwrap_err(),
            "state mismatch"
        );
        assert!(
            parse_callback("GET /callback?error=access_denied&state=S HTTP/1.1", "S")
                .unwrap_err()
                .contains("access_denied")
        );
        assert_eq!(
            parse_callback("GET /favicon.ico HTTP/1.1", "S").unwrap_err(),
            "not the callback path"
        );
    }

    type Hit = (String, String, String); // method, path, body
    struct Mock {
        base: String,
        hits: Arc<Mutex<Vec<Hit>>>,
    }

    /// OAuth + MCP mock. `register`: whether /register works.
    async fn mock(register: bool) -> Mock {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let hits: Arc<Mutex<Vec<Hit>>> = Default::default();
        let (b2, h2) = (base.clone(), hits.clone());
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let (base, hits) = (b2.clone(), h2.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let (head, body) = loop {
                        let n = s.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        let txt = String::from_utf8_lossy(&buf).to_string();
                        if let Some(i) = txt.find("\r\n\r\n") {
                            let head = txt[..i].to_string();
                            let cl = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if txt.len() >= i + 4 + cl {
                                break (head, txt[i + 4..i + 4 + cl].to_string());
                            }
                        }
                    };
                    let line = head.lines().next().unwrap().to_string();
                    let mut it = line.split_whitespace();
                    let (m, p) = (
                        it.next().unwrap().to_string(),
                        it.next().unwrap().to_string(),
                    );
                    hits.lock()
                        .unwrap()
                        .push((m.clone(), p.clone(), body.clone()));
                    let auth = head
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                        .unwrap_or("")
                        .to_string();
                    let (st, out): (&str, Value) = match p.as_str() {
                        "/.well-known/oauth-protected-resource/mcp"
                        | "/.well-known/oauth-protected-resource" => (
                            "200 OK",
                            json!({"resource": format!("{base}/mcp"), "authorization_servers":[base]}),
                        ),
                        "/.well-known/oauth-authorization-server" => (
                            "200 OK",
                            json!({"authorization_endpoint": format!("{base}/authorize"),
                                   "token_endpoint": format!("{base}/token"),
                                   "registration_endpoint": if register {json!(format!("{base}/register"))} else {Value::Null},
                                   "code_challenge_methods_supported":["S256"]}),
                        ),
                        "/register" if register => {
                            ("201 Created", json!({"client_id":"dyn-client"}))
                        }
                        "/token" => {
                            if body.contains("grant_type=refresh_token") {
                                if body.contains("refresh_token=R1") {
                                    ("200 OK", json!({"access_token":"A2","expires_in":3600}))
                                } else {
                                    ("400 Bad Request", json!({"error":"invalid_grant"}))
                                }
                            } else if body.contains("code=THECODE")
                                && body.contains("code_verifier=")
                            {
                                (
                                    "200 OK",
                                    json!({"access_token":"A1","refresh_token":"R1","expires_in":1}),
                                )
                            } else {
                                ("400 Bad Request", json!({"error":"invalid_request"}))
                            }
                        }
                        "/mcp" => {
                            if auth.contains("Bearer A2") {
                                ("200 OK", json!({"ok":true}))
                            } else {
                                ("401 Unauthorized", json!({}))
                            }
                        }
                        _ => ("404 Not Found", json!({})),
                    };
                    let b = out.to_string();
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 {st}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                                b.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        Mock { base, hits }
    }

    /// The "browser": parse the auth URL and hit its redirect_uri with a code.
    fn fake_browser(seen: Arc<Mutex<Vec<String>>>) -> impl Fn(&str) + Send + Sync {
        move |url: &str| {
            seen.lock().unwrap().push(url.to_string());
            let u = reqwest::Url::parse(url).unwrap();
            let q: BTreeMap<String, String> = u.query_pairs().into_owned().collect();
            let cb = format!(
                "{}?code=THECODE&state={}",
                q["redirect_uri"],
                reqwest::Url::parse("http://x/")
                    .map(|mut x| {
                        x.query_pairs_mut().append_pair("s", &q["state"]);
                        x.query().unwrap()[2..].to_string()
                    })
                    .unwrap()
            );
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let _ = reqwest::get(&cb).await;
                });
            });
        }
    }

    fn opts(m: &Mock) -> LoginOpts {
        LoginOpts {
            name: "demo".into(),
            url: format!("{}/mcp", m.base),
            client_id: None,
            client_secret: None,
            scope: Some("read".into()),
            wait: Duration::from_secs(10),
        }
    }

    #[tokio::test]
    async fn full_login_refresh_and_bearer() {
        let m = mock(true).await;
        let d = tempfile::tempdir().unwrap();
        let store = SecretStore::file(d.path().join("secrets.json"));
        let cf = d.path().join("connections.json");
        let seen = Arc::new(Mutex::new(vec![]));
        let conn = login(&opts(&m), &store, &cf, &fake_browser(seen.clone()))
            .await
            .unwrap();
        assert_eq!(conn.client_id, "dyn-client");
        let url = seen.lock().unwrap()[0].clone();
        assert!(url.contains("code_challenge_method=S256"), "{url}");
        assert!(url.contains("scope=read"), "{url}");
        assert!(url.contains("resource="), "{url}");
        let tokens = load_tokens(&store, "demo").unwrap().unwrap();
        assert_eq!(tokens.access_token, "A1");
        // metadata file holds no secrets
        let meta = std::fs::read_to_string(&cf).unwrap();
        assert!(!meta.contains("A1") && !meta.contains("R1"));

        // token expires in 1s -> within the 60s skew -> bearer_for refreshes
        let b = bearer_for_in("demo", &format!("{}/mcp", m.base), &store, &cf).await;
        assert_eq!(b.as_deref(), Some("A2"));
        assert!(load_connections(&cf)["demo"].expires_at > now() + 3000);
        // fresh now: no second refresh
        let n_before = m
            .hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.1 == "/token")
            .count();
        assert_eq!(
            bearer_for_in("demo", &format!("{}/mcp", m.base), &store, &cf)
                .await
                .as_deref(),
            Some("A2")
        );
        let n_after = m
            .hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.1 == "/token")
            .count();
        assert_eq!(n_before, n_after);
        // URL mismatch -> no token
        assert!(bearer_for_in("demo", "http://other/mcp", &store, &cf)
            .await
            .is_none());

        // The token authenticates against the mock MCP endpoint.
        let r = reqwest::Client::new()
            .post(format!("{}/mcp", m.base))
            .header("Authorization", format!("Bearer {}", b.unwrap()))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);

        assert!(disconnect("demo", &store, &cf).unwrap());
        assert!(load_connections(&cf).is_empty());
        assert!(load_tokens(&store, "demo").unwrap().is_none());
    }

    #[tokio::test]
    async fn preregistered_client_skips_registration_and_sends_secret() {
        let m = mock(false).await;
        let d = tempfile::tempdir().unwrap();
        let store = SecretStore::file(d.path().join("secrets.json"));
        let cf = d.path().join("connections.json");
        let mut o = opts(&m);
        o.client_id = Some("my-app".into());
        o.client_secret = Some("shh".into());
        let seen = Arc::new(Mutex::new(vec![]));
        login(&o, &store, &cf, &fake_browser(seen)).await.unwrap();
        let hits = m.hits.lock().unwrap().clone();
        assert!(!hits.iter().any(|h| h.1 == "/register"));
        let tok = hits.iter().find(|h| h.1 == "/token").unwrap();
        assert!(
            tok.2.contains("client_id=my-app") && tok.2.contains("client_secret=shh"),
            "{}",
            tok.2
        );
        assert_eq!(
            load_tokens(&store, "demo")
                .unwrap()
                .unwrap()
                .client_secret
                .as_deref(),
            Some("shh")
        );
    }

    #[tokio::test]
    async fn no_registration_and_no_client_id_is_an_error() {
        let m = mock(false).await;
        let d = tempfile::tempdir().unwrap();
        let store = SecretStore::file(d.path().join("s.json"));
        let e = login(&opts(&m), &store, &d.path().join("c.json"), &|_| {})
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("client-id"), "{e:#}");
    }

    #[tokio::test]
    async fn callback_timeout_and_denial() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let e = await_callback(l, "S", Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("timed out"));

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let t = tokio::spawn(async move { await_callback(l, "S", Duration::from_secs(5)).await });
        // wrong state is ignored, then a denial ends the wait
        let _ = reqwest::get(format!("http://127.0.0.1:{port}/callback?code=x&state=BAD")).await;
        let _ = reqwest::get(format!(
            "http://127.0.0.1:{port}/callback?error=access_denied&state=S"
        ))
        .await;
        let e = t.await.unwrap().unwrap_err();
        assert!(e.to_string().contains("access_denied"), "{e}");
    }

    #[tokio::test]
    async fn bearer_for_without_connection_is_none() {
        let d = tempfile::tempdir().unwrap();
        let store = SecretStore::file(d.path().join("s.json"));
        assert!(
            bearer_for_in("x", "http://h/mcp", &store, &d.path().join("c.json"))
                .await
                .is_none()
        );
    }

    #[test]
    fn oauth_client_precedence_flag_env_config_vault() {
        let none = |_: &str| None;
        let vault = |n: &str| (n == "CONNECTIONS_GITHUB_CLIENT_SECRET").then(|| "vs".to_string());
        // config id + vault secret
        let (i, s) = resolve_oauth_client("github", None, None, &none, Some("cid".into()), &vault);
        assert_eq!((i.as_deref(), s.as_deref()), (Some("cid"), Some("vs")));
        // env beats config and vault
        let env = |k: &str| match k {
            "DEV_TEAM_CONNECTIONS_GITHUB_CLIENT_ID" => Some("eid".to_string()),
            "DEV_TEAM_CONNECTIONS_GITHUB_CLIENT_SECRET" => Some("es".to_string()),
            _ => None,
        };
        let (i, s) = resolve_oauth_client("github", None, None, &env, Some("cid".into()), &vault);
        assert_eq!((i.as_deref(), s.as_deref()), (Some("eid"), Some("es")));
        // flags beat env
        let (i, s) = resolve_oauth_client(
            "github",
            Some("f".into()),
            Some("fs".into()),
            &env,
            None,
            &vault,
        );
        assert_eq!((i.as_deref(), s.as_deref()), (Some("f"), Some("fs")));
        // no id: no secret is invented from the vault
        let (i, s) = resolve_oauth_client("github", None, None, &none, None, &vault);
        assert_eq!((i, s), (None, None));
        assert_eq!(
            client_secret_vault_name("google-drive"),
            "CONNECTIONS_GOOGLE_DRIVE_CLIENT_SECRET"
        );
    }

    #[test]
    fn client_set_writes_config_id_and_vault_secret() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config.toml");
        let v = crate::secrets::Vault::new(SecretStore::file(d.path().join("secrets.json")));
        set_oauth_client(&cfg, &v, "github", "abc123", Some("topsecret")).unwrap();
        let t = crate::config_layers::read_user_table(&cfg).unwrap();
        assert_eq!(
            t["connections"]["oauth_clients"]["github"]["client_id"].as_str(),
            Some("abc123")
        );
        assert_eq!(
            v.get("CONNECTIONS_GITHUB_CLIENT_SECRET")
                .unwrap()
                .as_deref(),
            Some("topsecret")
        );
        assert!(set_oauth_client(&cfg, &v, "a.b", "x", None).is_err());
        assert!(redirect_uri_for("github").starts_with("http://"));
    }
}
