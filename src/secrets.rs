//! Secrets vault: named secrets kept in the OS keychain (or a 0600 file where there is none),
//! referenced from configuration as `secret://NAME`, and bound to exactly one https origin by an
//! HMAC-signed policy file so the mediated `call_api_with_secret` tool can use a secret without
//! the model ever seeing its value.
//!
//! * `secrets set|list|rm NAME` (the value is read from stdin, never printed),
//! * `secrets import FILE [--apply]` moves plaintext `.env` credentials into the vault and
//!   rewrites the file to `KEY=secret://KEY`,
//! * `secrets authorize NAME ORIGIN [--header H] [--remove] [--reset]` edits the origin policy,
//! * `secret://NAME` values in MCP server env/headers are resolved when the server is spawned.
use crate::connections::SecretStore;
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SCHEME: &str = "secret://";
const INDEX_KEY: &str = "vault:__index__";
const MAX_RESPONSE: usize = 256 * 1024;

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn key_of(name: &str) -> String {
    format!("vault:{name}")
}

// ------------------------------------------------------------------ vault

pub struct Vault {
    store: SecretStore,
}

impl Vault {
    pub fn new(store: SecretStore) -> Self {
        Self { store }
    }
    pub fn default_vault() -> Self {
        Self::new(SecretStore::default_store())
    }

    pub fn names(&self) -> Result<Vec<String>> {
        Ok(match self.store.get(INDEX_KEY)? {
            Some(s) => serde_json::from_str(&s).unwrap_or_default(),
            None => vec![],
        })
    }

    pub fn set(&self, name: &str, value: &str) -> Result<()> {
        if !valid_name(name) {
            bail!("invalid secret name `{name}` (letters, digits, `_`, `-`, `.`)");
        }
        if value.is_empty() {
            bail!("refusing to store an empty secret");
        }
        self.store.set(&key_of(name), value)?;
        let mut names = self.names()?;
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
            names.sort();
            self.store.set(INDEX_KEY, &serde_json::to_string(&names)?)?;
        }
        crate::redact::register_secret(value);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<Option<String>> {
        let v = self.store.get(&key_of(name))?;
        if let Some(v) = &v {
            crate::redact::register_secret(v);
        }
        Ok(v)
    }

    pub fn remove(&self, name: &str) -> Result<bool> {
        let had = self.get(name)?.is_some();
        self.store.delete(&key_of(name))?;
        let mut names = self.names()?;
        names.retain(|n| n != name);
        self.store.set(INDEX_KEY, &serde_json::to_string(&names)?)?;
        Ok(had)
    }
}

// ------------------------------------------------------------------ origin policy

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Binding {
    pub origin: String,
    /// Header that carries the secret (default `Authorization`, sent as `Bearer <value>`).
    #[serde(default)]
    pub header: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Policy {
    pub bindings: BTreeMap<String, Binding>,
}

#[derive(Serialize, Deserialize)]
struct Signed {
    policy: Policy,
    mac: String,
}

pub struct PolicyStore {
    dir: PathBuf,
}

impl PolicyStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
    pub fn default_store() -> Self {
        Self::new(crate::paths::home())
    }
    /// Directory holding the signed policy and its key. It is hidden from sandboxed children
    /// (it lives under the dev-team home) and owner-only (0700).
    pub fn policy_dir(&self) -> PathBuf {
        self.dir.join("secret-request-policy")
    }
    fn file(&self) -> PathBuf {
        self.policy_dir().join("policy.json")
    }
    fn legacy_file(&self) -> PathBuf {
        self.dir.join("secrets_policy.json")
    }
    fn key(&self) -> Result<Vec<u8>> {
        let p = self.policy_dir().join("hmac.key");
        #[cfg(unix)]
        if !self.policy_dir().exists() {
            std::fs::create_dir_all(self.policy_dir())?;
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(self.policy_dir(), std::fs::Permissions::from_mode(0o700));
        }
        if let Ok(k) = std::fs::read(&p) {
            if k.len() >= 32 {
                return Ok(k);
            }
        }
        std::fs::create_dir_all(p.parent().unwrap())?;
        // Serialised and atomic: concurrent first uses agree on one key, and a crash can never
        // leave a short key file behind (an earlier short or empty one is replaced).
        let _lock = crate::store::FileLock::acquire(&p)?;
        if let Ok(k) = std::fs::read(&p) {
            if k.len() >= 32 {
                return Ok(k);
            }
        }
        let mut key = uuid::Uuid::new_v4().as_bytes().to_vec();
        key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        write_private(&p, &key, false)?;
        Ok(key)
    }
    fn mac(&self, p: &Policy) -> Result<String> {
        let mut m = Hmac::<Sha256>::new_from_slice(&self.key()?).map_err(|e| anyhow!("{e}"))?;
        m.update(serde_json::to_string(p)?.as_bytes());
        Ok(hex::encode(m.finalize().into_bytes()))
    }

    /// The signed policy. A missing file is an empty policy; a tampered one is an error (so
    /// nothing is authorized until the operator repairs it with `authorize --reset`).
    pub fn load(&self) -> Result<Policy> {
        let text = match std::fs::read_to_string(self.file()) {
            Ok(t) => t,
            // Pre-relocation policy (signed with the old key under trust/): never trusted, so
            // nothing is authorized until it is rebuilt with `authorize --reset`.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.legacy_file().exists() => {
                bail!("secrets policy is in the legacy location and unsigned for the new key; run `secrets authorize NAME ORIGIN --reset` to rebuild it")
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Policy::default()),
            Err(e) => return Err(e).context("read secrets policy"),
        };
        let s: Signed = serde_json::from_str(&text).context("secrets policy is not valid JSON")?;
        if s.mac != self.mac(&s.policy)? {
            bail!("secrets policy signature is invalid (edited by hand?); run `secrets authorize NAME ORIGIN --reset` to rebuild it");
        }
        Ok(s.policy)
    }

    pub fn save(&self, p: &Policy) -> Result<()> {
        let s = Signed {
            policy: p.clone(),
            mac: self.mac(p)?,
        };
        write_private(
            &self.file(),
            serde_json::to_string_pretty(&s)?.as_bytes(),
            false,
        )
    }

    /// Bind `name` to `origin`; `remove` unbinds; `reset` discards every binding first (and is
    /// the only way past a tampered file).
    pub fn authorize(
        &self,
        name: &str,
        origin: &str,
        header: Option<&str>,
        remove: bool,
        reset: bool,
    ) -> Result<Policy> {
        // The whole load-modify-save is one critical section: concurrent authorizes must not
        // lose each other's bindings.
        std::fs::create_dir_all(self.policy_dir())?;
        let _lock = crate::store::FileLock::acquire(&self.file())?;
        let mut p = if reset {
            Policy::default()
        } else {
            self.load()?
        };
        if remove {
            p.bindings.remove(name);
        } else {
            let origin = normalize_origin(origin)?;
            if let Some(h) = header {
                if h.is_empty() || !h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    bail!("invalid header name `{h}`");
                }
            }
            p.bindings.insert(
                name.to_string(),
                Binding {
                    origin,
                    header: header.map(String::from),
                },
            );
        }
        self.save(&p)?;
        Ok(p)
    }
}

/// Write `data` to `path` with mode 0600. `create_new` fails if the file exists. Otherwise the
/// file is replaced atomically (private temp file, fsync, rename), so a concurrent reader or a
/// crash never sees a truncated or partial file.
fn write_private(path: &Path, data: &[u8], create_new: bool) -> Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    if create_new {
        o.open(path)?.write_all(data)?;
        return Ok(());
    }
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp{}", uuid::Uuid::new_v4().simple()));
    let tmp = path.with_file_name(name);
    let res = (|| -> Result<()> {
        let mut f = o.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// `https://host[:port]` (default port dropped, host lowercased); anything else is refused.
pub fn normalize_origin(s: &str) -> Result<String> {
    let u = reqwest::Url::parse(s.trim()).map_err(|e| anyhow!("bad origin `{s}`: {e}"))?;
    if u.scheme() != "https" {
        bail!("only https origins can hold a secret");
    }
    if u.path() != "/" && !u.path().is_empty() || u.query().is_some() || u.fragment().is_some() {
        bail!("give an origin (scheme://host[:port]) without a path");
    }
    if !u.username().is_empty() || u.password().is_some() {
        bail!("an origin carries no credentials");
    }
    let host = u.host_str().ok_or_else(|| anyhow!("origin has no host"))?;
    Ok(match u.port() {
        Some(p) => format!("https://{}:{p}", host.to_ascii_lowercase()),
        None => format!("https://{}", host.to_ascii_lowercase()),
    })
}

// ------------------------------------------------------------------ references

/// `secret://NAME` -> NAME.
pub fn reference(v: &str) -> Option<&str> {
    v.strip_prefix(SCHEME).filter(|n| valid_name(n))
}

/// Replace every `secret://NAME` value of `map` with its vault value. An unknown secret is an
/// error that names the secret (never a value).
pub fn resolve_map_with(
    vault: &Vault,
    map: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    map.iter()
        .map(|(k, v)| match reference(v) {
            Some(n) => vault
                .get(n)?
                .map(|val| (k.clone(), val))
                .ok_or_else(|| anyhow!("secret `{n}` (referenced by `{k}`) is not in the vault; run `dev-team secrets set {n}`")),
            None => Ok((k.clone(), v.clone())),
        })
        .collect()
}

pub fn resolve_map(map: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    if !map.values().any(|v| reference(v).is_some()) {
        return Ok(map.clone());
    }
    resolve_map_with(&Vault::default_vault(), map)
}

// ------------------------------------------------------------------ .env import

/// `KEY=VALUE` lines of a dotenv file that hold a plaintext value.
pub fn parse_env_line(line: &str) -> Option<(String, String)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return None;
    }
    let t = t.strip_prefix("export ").unwrap_or(t);
    let (k, v) = t.split_once('=')?;
    let k = k.trim();
    if !valid_name(k) {
        return None;
    }
    let v = v.trim();
    let v = if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        &v[1..v.len() - 1]
    } else {
        v
    };
    (!v.is_empty() && !v.starts_with(SCHEME)).then(|| (k.to_string(), v.to_string()))
}

/// Move plaintext values into the vault and rewrite `path` to reference them. Without `apply`
/// only the key names are returned. The original is kept as `<path>.bak` (owner-only).
pub fn import_env(vault: &Vault, path: &Path, apply: bool) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut keys = vec![];
    let mut out = String::new();
    for line in text.lines() {
        match parse_env_line(line) {
            Some((k, v)) => {
                keys.push(k.clone());
                if apply {
                    vault.set(&k, &v)?;
                    let export = if line.trim_start().starts_with("export ") {
                        "export "
                    } else {
                        ""
                    };
                    out.push_str(&format!("{export}{k}={SCHEME}{k}\n"));
                    continue;
                }
                out.push_str(line);
                out.push('\n');
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if apply && !keys.is_empty() {
        let bak = PathBuf::from(format!("{}.bak", path.display()));
        write_private(&bak, text.as_bytes(), false)?;
        write_private(path, out.as_bytes(), false)?;
    }
    Ok(keys)
}

/// Credential keys of the data-home `.env` that every reader resolves as `secret://KEY`
/// (Jira tokens, channel secrets). Everything else in the file is left alone.
pub const IMPORTABLE_KEYS: &[&str] = &[
    "JIRA_API_TOKEN",
    "JIRA_TOKEN",
    "JIRA_PAT",
    "JIRA_PASSWORD",
    "SLACK_BOT_TOKEN",
    "SLACK_APP_TOKEN",
    "SLACK_SIGNING_SECRET",
    "TELEGRAM_BOT_TOKEN",
    "TELEGRAM_WEBHOOK_SECRET",
    "DEV_TEAM_GATEWAY_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

/// Migrate only [`IMPORTABLE_KEYS`] from `<home>/.env`, rewriting each migrated line to a
/// `secret://KEY` reference. Returns the migrated key names.
pub fn import_home_env(vault: &Vault, home: &Path, apply: bool) -> Result<Vec<String>> {
    let path = home.join(".env");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let mut keys = vec![];
    let mut out = String::new();
    for line in text.lines() {
        match parse_env_line(line).filter(|(k, _)| IMPORTABLE_KEYS.contains(&k.as_str())) {
            Some((k, v)) => {
                keys.push(k.clone());
                if apply {
                    vault.set(&k, &v)?;
                    let export = if line.trim_start().starts_with("export ") {
                        "export "
                    } else {
                        ""
                    };
                    out.push_str(&format!("{export}{k}={SCHEME}{k}\n"));
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if apply && !keys.is_empty() {
        write_private(&path, out.as_bytes(), false)?;
    }
    Ok(keys)
}

// ------------------------------------------------------------------ CLI

#[derive(clap::Subcommand, Debug, Clone)]
pub enum SecretsCmd {
    /// Store a secret; the value is read from stdin and never printed.
    Set { name: String },
    /// List secret names and their origin bindings (never values).
    List,
    /// Delete a secret and its binding.
    Rm { name: String },
    /// Move the data-home `.env` credential keys (Jira tokens, channel secrets) into the vault and
    /// rewrite each migrated line to a `secret://KEY` reference.
    Import {
        /// Show which keys would migrate without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Bind a secret to one https origin for `call_api_with_secret`.
    Authorize {
        name: String,
        /// `https://host[:port]`; required unless --remove or --reset (exit 2).
        origin: Option<String>,
        /// Header that carries the secret (default: Authorization: Bearer).
        #[arg(long)]
        header: Option<String>,
        #[arg(long)]
        remove: bool,
        /// Discard every binding first (repairs a tampered policy).
        #[arg(long)]
        reset: bool,
    },
}

fn read_secret_value() -> Result<String> {
    use std::io::{BufRead, IsTerminal};
    let tty = std::io::stdin().is_terminal();
    if tty {
        eprint!("value (input hidden): ");
        let _ = std::process::Command::new("stty").arg("-echo").status();
    }
    let mut line = String::new();
    let r = std::io::stdin().lock().read_line(&mut line);
    if tty {
        let _ = std::process::Command::new("stty").arg("echo").status();
        eprintln!();
    }
    r?;
    let v = line.trim_end_matches(['\n', '\r']).to_string();
    if v.is_empty() {
        bail!("no value given on stdin");
    }
    Ok(v)
}

/// Name-only audit row for a vault operation (values are never recorded).
fn emit_secret_row(op: &str, name: &str, outcome: &str) {
    crate::store::sel::emit_tool(op, "operator", outcome, name, None);
}

pub fn run_cmd(cmd: SecretsCmd) -> Result<String> {
    if let SecretsCmd::Authorize {
        origin: None,
        remove: false,
        reset: false,
        ..
    } = &cmd
    {
        eprintln!("usage: dev-team secrets authorize NAME ORIGIN (ORIGIN is required unless --remove or --reset)");
        std::process::exit(2);
    }
    let vault = Vault::default_vault();
    let pol = PolicyStore::default_store();
    run_with(cmd, &vault, &pol, &mut read_secret_value)
}

pub fn run_with(
    cmd: SecretsCmd,
    vault: &Vault,
    pol: &PolicyStore,
    read_value: &mut dyn FnMut() -> Result<String>,
) -> Result<String> {
    Ok(match cmd {
        SecretsCmd::Set { name } => {
            if !valid_name(&name) {
                bail!("invalid secret name `{name}`");
            }
            vault.set(&name, &read_value()?)?;
            emit_secret_row("secrets_set", &name, "completed");
            format!("stored `{name}` (reference it as {SCHEME}{name})")
        }
        SecretsCmd::List => {
            let p = pol.load().unwrap_or_default();
            let names = vault.names()?;
            if names.is_empty() {
                "no secrets".to_string()
            } else {
                names
                    .iter()
                    .map(|n| match p.bindings.get(n) {
                        Some(b) => format!(
                            "{n}  -> {}{}",
                            b.origin,
                            b.header
                                .as_deref()
                                .map(|h| format!(" ({h})"))
                                .unwrap_or_default()
                        ),
                        None => format!("{n}  (no origin authorized)"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        SecretsCmd::Rm { name } => {
            let had = vault.remove(&name)?;
            emit_secret_row("secrets_rm", &name, "completed");
            let _ = pol.authorize(&name, "", None, true, false);
            if had {
                format!("removed `{name}`")
            } else {
                format!("`{name}` was not stored")
            }
        }
        SecretsCmd::Import { dry_run } => {
            let home = crate::paths::home();
            let keys = import_home_env(vault, &home, !dry_run)?;
            if keys.is_empty() {
                "nothing to import".into()
            } else if !dry_run {
                for k in &keys {
                    emit_secret_row("secrets_import", k, "completed");
                }
                format!(
                    "migrated {} secret(s) ({}); {} now references them",
                    keys.len(),
                    keys.join(", "),
                    home.join(".env").display()
                )
            } else {
                format!(
                    "would migrate {} secret(s): {} (re-run without --dry-run)",
                    keys.len(),
                    keys.join(", ")
                )
            }
        }
        SecretsCmd::Authorize {
            name,
            origin,
            header,
            remove,
            reset,
        } => {
            let origin = match origin {
                Some(o) => o,
                None if remove || reset => String::new(),
                None => bail!("usage: secrets authorize NAME ORIGIN (ORIGIN is required unless --remove or --reset)"),
            };
            let p = pol.authorize(&name, &origin, header.as_deref(), remove, reset)?;
            let op = if remove {
                "secrets_unauthorize"
            } else {
                "secrets_authorize"
            };
            emit_secret_row(op, &name, "completed");
            match p.bindings.get(&name) {
                Some(b) => format!("`{name}` may be sent only to {}", b.origin),
                None => format!("`{name}` has no authorized origin"),
            }
        }
    })
}

// ------------------------------------------------------------------ mediated request tool

/// `call_api_with_secret {secret, method, url, body?}`: sends a request with the secret attached
/// by the tool, only to the origin the operator bound it to; the value never reaches the model
/// and is masked in the response.
pub struct CallApiWithSecret;

impl CallApiWithSecret {
    /// Everything the tool checks before touching the network.
    pub fn plan(
        pol: &Policy,
        secret: &str,
        method: &str,
        url: &str,
    ) -> Result<(reqwest::Url, reqwest::Method, Binding)> {
        let b = pol
            .bindings
            .get(secret)
            .ok_or_else(|| anyhow!("secret `{secret}` has no authorized origin; the user must run `dev-team secrets authorize {secret} <origin>`"))?
            .clone();
        let u = reqwest::Url::parse(url).map_err(|e| anyhow!("bad url: {e}"))?;
        if u.scheme() != "https" {
            bail!("secrets are only sent over https");
        }
        if !u.username().is_empty() || u.password().is_some() {
            bail!("url must not carry credentials");
        }
        let origin = normalize_origin(&format!(
            "https://{}{}",
            u.host_str().unwrap_or(""),
            u.port().map(|p| format!(":{p}")).unwrap_or_default()
        ))?;
        if origin != b.origin {
            bail!(
                "secret `{secret}` is authorized for {} only, not {origin}",
                b.origin
            );
        }
        let m = match method.to_ascii_uppercase().as_str() {
            "GET" => reqwest::Method::GET,
            "POST" => reqwest::Method::POST,
            "PUT" => reqwest::Method::PUT,
            "PATCH" => reqwest::Method::PATCH,
            "DELETE" => reqwest::Method::DELETE,
            "HEAD" => reqwest::Method::HEAD,
            o => bail!("unsupported method `{o}`"),
        };
        Ok((u, m, b))
    }
}

#[async_trait]
impl crate::tools::builtin::ExtraTool for CallApiWithSecret {
    fn spec(&self) -> crate::types::ToolSpec {
        crate::types::ToolSpec {
            name: "call_api_with_secret".into(),
            description: "Send an HTTPS request with a vault secret attached by the tool. The secret is only ever sent to the origin the user authorized for it; its value is never shown.".into(),
            input_schema: json!({"type":"object","properties":{
                "secret":{"type":"string","description":"Vault secret name"},
                "method":{"type":"string","enum":["GET","POST","PUT","PATCH","DELETE","HEAD"]},
                "url":{"type":"string","maxLength":2048},
                "body":{"type":"string","maxLength":65536,"description":"Request body (JSON text)"}
            },"required":["secret","method","url"],"additionalProperties":false}),
        }
    }
    fn requires_approval(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> crate::tools::ToolOutput {
        use crate::tools::ToolOutput;
        let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let pol = match PolicyStore::default_store().load() {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(format!("{e:#}")),
        };
        let (url, method, b) = match Self::plan(&pol, s("secret"), s("method"), s("url")) {
            Ok(x) => x,
            Err(e) => return ToolOutput::err(format!("{e:#}")),
        };
        if let Err(e) = crate::governance::effective().check_url(url.as_str()) {
            return ToolOutput::err(format!("egress policy: {e}"));
        }
        let value = match Vault::default_vault().get(s("secret")) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolOutput::err(format!("secret `{}` is not in the vault", s("secret")))
            }
            Err(e) => return ToolOutput::err(format!("vault: {e:#}")),
        };
        let client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
        {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("http client: {e}")),
        };
        let header = b.header.clone().unwrap_or_else(|| "Authorization".into());
        let hv = if header.eq_ignore_ascii_case("authorization") && !value.contains(' ') {
            format!("Bearer {value}")
        } else {
            value.clone()
        };
        let mut req = client.request(method, url).header(&header, hv);
        let body = s("body");
        if !body.is_empty() {
            req = req
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        match req.send().await {
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                let mut text: String = text.chars().take(MAX_RESPONSE).collect();
                text = crate::redact::redact_with(&text, &[value.as_str()]);
                let out = format!("HTTP {}\n{text}", status.as_u16());
                if status.is_success() {
                    ToolOutput::ok(out)
                } else {
                    ToolOutput::err(out)
                }
            }
            Err(e) => ToolOutput::err(crate::redact::redact_with(
                &format!("request failed: {e}"),
                &[value.as_str()],
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx() -> (tempfile::TempDir, Vault, PolicyStore) {
        let d = tempfile::tempdir().unwrap();
        let v = Vault::new(SecretStore::file(d.path().join("secrets.json")));
        let p = PolicyStore::new(d.path());
        (d, v, p)
    }

    #[test]
    fn concurrent_authorizes_keep_every_binding_and_the_file_always_parses() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let ts: Vec<_> = (0..6)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let ps = PolicyStore::new(&dir);
                    ps.authorize(
                        &format!("KEY_{i}"),
                        "https://example.com",
                        None,
                        false,
                        false,
                    )
                    .unwrap();
                    // Readers never see a truncated policy.
                    ps.load().unwrap();
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(PolicyStore::new(&dir).load().unwrap().bindings.len(), 6);
    }

    #[test]
    fn a_short_key_file_from_a_crash_is_replaced() {
        let d = tempfile::tempdir().unwrap();
        let ps = PolicyStore::new(d.path());
        let kp = d.path().join("trust").join("secrets_hmac.key");
        std::fs::create_dir_all(kp.parent().unwrap()).unwrap();
        std::fs::write(&kp, b"").unwrap();
        let k = ps.key().unwrap();
        assert!(k.len() >= 32);
        assert_eq!(ps.key().unwrap(), k);
        ps.authorize("A", "https://example.com", None, false, false)
            .unwrap();
        assert!(ps.load().is_ok());
    }

    #[test]
    fn vault_set_list_remove_and_never_prints_values() {
        let (_d, v, p) = fx();
        let mut read = || Ok("s3cr3t-value".to_string());
        let out = run_with(
            SecretsCmd::Set {
                name: "API_KEY".into(),
            },
            &v,
            &p,
            &mut read,
        )
        .unwrap();
        assert!(!out.contains("s3cr3t"));
        let list = run_with(SecretsCmd::List, &v, &p, &mut read).unwrap();
        assert!(list.contains("API_KEY") && list.contains("no origin") && !list.contains("s3cr3t"));
        assert_eq!(v.get("API_KEY").unwrap().as_deref(), Some("s3cr3t-value"));
        assert!(run_with(
            SecretsCmd::Set {
                name: "bad name".into()
            },
            &v,
            &p,
            &mut read
        )
        .is_err());
        run_with(
            SecretsCmd::Rm {
                name: "API_KEY".into(),
            },
            &v,
            &p,
            &mut read,
        )
        .unwrap();
        assert!(v.get("API_KEY").unwrap().is_none() && v.names().unwrap().is_empty());
    }

    #[test]
    fn policy_is_signed_and_origins_are_exact() {
        let (_d, _v, p) = fx();
        let pol = p
            .authorize(
                "K",
                "https://API.Example.com",
                Some("X-Api-Key"),
                false,
                false,
            )
            .unwrap();
        assert_eq!(pol.bindings["K"].origin, "https://api.example.com");
        assert!(p
            .authorize("K", "http://api.example.com", None, false, false)
            .is_err());
        assert!(p
            .authorize("K", "https://api.example.com/v1", None, false, false)
            .is_err());
        // hand-editing breaks the signature and nothing is authorized until reset
        let f = p.policy_dir().join("policy.json");
        let t = std::fs::read_to_string(&f)
            .unwrap()
            .replace("api.example.com", "evil.example.com");
        std::fs::write(&f, t).unwrap();
        assert!(p.load().unwrap_err().to_string().contains("signature"));
        p.authorize("K", "https://ok.example.com", None, false, true)
            .unwrap();
        assert_eq!(
            p.load().unwrap().bindings["K"].origin,
            "https://ok.example.com"
        );
        p.authorize("K", "", None, true, false).unwrap();
        assert!(p.load().unwrap().bindings.is_empty());
    }

    #[test]
    fn tool_only_plans_requests_to_the_authorized_origin() {
        let (_d, _v, p) = fx();
        let pol = p
            .authorize("K", "https://api.example.com", None, false, false)
            .unwrap();
        assert!(
            CallApiWithSecret::plan(&pol, "K", "GET", "https://api.example.com/v1/x?y=1").is_ok()
        );
        for bad in [
            "https://api.example.com.evil.io/x",
            "http://api.example.com/x",
            "https://api.example.com:8443/x",
            "https://user:pw@api.example.com/x",
            "https://evil.io/x",
        ] {
            assert!(
                CallApiWithSecret::plan(&pol, "K", "GET", bad).is_err(),
                "{bad}"
            );
        }
        assert!(CallApiWithSecret::plan(&pol, "OTHER", "GET", "https://api.example.com/").is_err());
        assert!(CallApiWithSecret::plan(&pol, "K", "TRACE", "https://api.example.com/").is_err());
    }

    #[test]
    fn home_env_import_only_migrates_credential_keys() {
        let (d, v, _p) = fx();
        let f = d.path().join(".env");
        std::fs::write(
            &f,
            "JIRA_API_TOKEN=abc\nexport SLACK_BOT_TOKEN='xoxb-1'\nOTHER=keep\nAWS_PROFILE=dev\n",
        )
        .unwrap();
        let dry = import_home_env(&v, d.path(), false).unwrap();
        assert_eq!(dry, ["JIRA_API_TOKEN", "SLACK_BOT_TOKEN"]);
        assert!(std::fs::read_to_string(&f).unwrap().contains("abc"));
        import_home_env(&v, d.path(), true).unwrap();
        let after = std::fs::read_to_string(&f).unwrap();
        assert!(after.contains("JIRA_API_TOKEN=secret://JIRA_API_TOKEN"));
        assert!(after.contains("export SLACK_BOT_TOKEN=secret://SLACK_BOT_TOKEN"));
        assert!(after.contains("OTHER=keep") && after.contains("AWS_PROFILE=dev"));
        assert_eq!(v.get("SLACK_BOT_TOKEN").unwrap().as_deref(), Some("xoxb-1"));
    }

    #[test]
    fn authorize_requires_an_origin_when_adding() {
        let (_d, v, p) = fx();
        let cmd = |origin: Option<&str>, remove: bool| SecretsCmd::Authorize {
            name: "K".into(),
            origin: origin.map(String::from),
            header: None,
            remove,
            reset: false,
        };
        let mut rv = || Ok("x".to_string());
        assert!(run_with(cmd(None, false), &v, &p, &mut rv).is_err());
        run_with(cmd(Some("https://a.example.com"), false), &v, &p, &mut rv).unwrap();
        run_with(cmd(None, true), &v, &p, &mut rv).unwrap();
        assert!(p.policy_dir().join("hmac.key").exists());
    }

    #[test]
    fn env_import_rewrites_to_references_and_references_resolve() {
        let (d, v, _p) = fx();
        let f = d.path().join(".env");
        std::fs::write(
            &f,
            "# comment\nAPI_TOKEN=abc123xyz\nexport DB_PASS=\"p@ss word\"\nEMPTY=\nALREADY=secret://ALREADY\nPLAIN_NUM=1\n",
        )
        .unwrap();
        let dry = import_env(&v, &f, false).unwrap();
        assert_eq!(dry, ["API_TOKEN", "DB_PASS", "PLAIN_NUM"]);
        assert!(
            std::fs::read_to_string(&f).unwrap().contains("abc123xyz"),
            "dry run changes nothing"
        );
        import_env(&v, &f, true).unwrap();
        let after = std::fs::read_to_string(&f).unwrap();
        assert!(after.contains("API_TOKEN=secret://API_TOKEN"));
        assert!(after.contains("export DB_PASS=secret://DB_PASS"));
        assert!(!after.contains("abc123xyz") && !after.contains("p@ss word"));
        assert!(d.path().join(".env.bak").exists());
        assert_eq!(v.get("DB_PASS").unwrap().as_deref(), Some("p@ss word"));
        let mut m = BTreeMap::new();
        m.insert("TOKEN".to_string(), "secret://API_TOKEN".to_string());
        m.insert("PLAIN".to_string(), "x".to_string());
        let r = resolve_map_with(&v, &m).unwrap();
        assert_eq!(r["TOKEN"], "abc123xyz");
        assert_eq!(r["PLAIN"], "x");
        m.insert("MISSING".into(), "secret://NOPE".into());
        let e = resolve_map_with(&v, &m).unwrap_err().to_string();
        assert!(e.contains("NOPE") && !e.contains("abc123xyz"));
    }
}
