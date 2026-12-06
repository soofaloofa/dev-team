//! Remote CLI over ssh: named remote dev-team hosts ("instances"), command forwarding, loopback
//! gateway tunnels and session transfer. Host types: plain ssh, or EC2 through AWS SSM Session
//! Manager (an ssh `ProxyCommand`; no inbound port needed).
//!
//! Registry: `<home>/instances.json`. The ssh binary is `$DEV_TEAM_SSH` (default `ssh`) so tests
//! and wrappers can substitute it. Nothing here opens a connection until a verb that needs one
//! runs; `--dry-run` prints the ssh argv instead of executing.
use crate::store::sessions::{SessionMeta, SessionStore};
use crate::types::Message;
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_REMOTE_PORT: u16 = 8787;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Instance {
    pub name: String,
    /// ssh host (or EC2 instance id when `method` is `ssm`).
    pub host: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub identity: Option<String>,
    /// dev-team binary on the remote.
    #[serde(default = "default_bin")]
    pub bin: String,
    /// `ssh` (default) or `ssm`.
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    /// Remote loopback gateway port a tunnel forwards to.
    #[serde(default = "default_remote_port")]
    pub remote_port: u16,
}
fn default_bin() -> String {
    "dev-team".into()
}
fn default_method() -> String {
    "ssh".into()
}
fn default_remote_port() -> u16 {
    DEFAULT_REMOTE_PORT
}

fn ok_token(s: &str, extra: &[char]) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.len() <= 253
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || extra.contains(&c)
        })
}

impl Instance {
    /// Reject anything that could become an ssh option or shell syntax.
    pub fn validate(&self) -> Result<()> {
        if !ok_token(&self.name, &[]) || self.name.len() > 64 {
            bail!(
                "invalid instance name {:?} (letters, digits, . _ -)",
                self.name
            );
        }
        match self.method.as_str() {
            "ssh" => {
                if !ok_token(&self.host, &[':']) {
                    bail!("invalid host {:?}", self.host);
                }
            }
            "ssm" => {
                let id = &self.host;
                let hex_ok = |r: &str| r.len() >= 8 && r.chars().all(|c| c.is_ascii_hexdigit());
                let ok = id
                    .strip_prefix("i-")
                    .or_else(|| id.strip_prefix("mi-"))
                    .is_some_and(hex_ok);
                if !ok {
                    bail!("ssm method needs an instance id (i-... or mi-...), got {id:?}");
                }
            }
            m => bail!("unknown method {m:?} (ssh | ssm)"),
        }
        if let Some(u) = &self.user {
            if !ok_token(u, &[]) {
                bail!("invalid user {u:?}");
            }
        }
        for (what, v) in [("region", &self.region), ("profile", &self.profile)] {
            if let Some(v) = v {
                if !ok_token(v, &[]) {
                    bail!("invalid {what} {v:?}");
                }
            }
        }
        if let Some(i) = &self.identity {
            if i.starts_with('-') || i.contains(['\n', '\0']) {
                bail!("invalid identity path");
            }
        }
        if self.bin.is_empty() || self.bin.starts_with('-') || self.bin.contains(['\n', '\0', ' '])
        {
            bail!("invalid remote binary {:?}", self.bin);
        }
        Ok(())
    }

    fn target(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// Common ssh options + target (everything before the remote command / `-N -L`).
    pub fn ssh_base(&self) -> Vec<String> {
        let mut a: Vec<String> = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=15"]
            .map(String::from)
            .into();
        if let Some(p) = self.port {
            a.extend(["-p".into(), p.to_string()]);
        }
        if let Some(i) = &self.identity {
            a.extend(["-i".into(), i.clone()]);
        }
        if self.method == "ssm" {
            let mut pc = format!(
                "aws ssm start-session --target {} --document-name AWS-StartSSHSession --parameters portNumber=%p",
                self.host
            );
            if let Some(r) = &self.region {
                pc.push_str(&format!(" --region {r}"));
            }
            if let Some(p) = &self.profile {
                pc.push_str(&format!(" --profile {p}"));
            }
            a.extend(["-o".into(), format!("ProxyCommand={pc}")]);
            a.extend(["-o".into(), "StrictHostKeyChecking=accept-new".into()]);
        }
        a.push(self.target());
        a
    }

    /// argv (without the ssh program) that runs `bin <args>` on the remote.
    pub fn command_argv(&self, args: &[String]) -> Vec<String> {
        let mut a = self.ssh_base();
        let mut words = vec![self.bin.clone()];
        words.extend(args.iter().cloned());
        a.push(
            words
                .iter()
                .map(|w| shell_quote(w))
                .collect::<Vec<_>>()
                .join(" "),
        );
        a
    }

    /// argv for a loopback `-L` forward to the remote gateway.
    pub fn tunnel_argv(&self, local_port: u16) -> Vec<String> {
        let mut a = vec![
            "-N".into(),
            "-o".into(),
            "ExitOnForwardFailure=yes".into(),
            "-L".into(),
            format!("127.0.0.1:{local_port}:127.0.0.1:{}", self.remote_port),
        ];
        a.extend(self.ssh_base());
        a
    }
}

/// POSIX single-quote a word for the remote shell (bare when it is plainly safe).
pub fn shell_quote(w: &str) -> String {
    if !w.is_empty()
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:@%+,".contains(c))
    {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\\''"))
    }
}

pub struct Registry {
    path: PathBuf,
}

impl Registry {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::home().join("instances.json"))
    }
    pub fn list(&self) -> Result<Vec<Instance>> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => {
                let m: BTreeMap<String, Instance> = serde_json::from_str(&s)
                    .with_context(|| format!("parse {}", self.path.display()))?;
                Ok(m.into_values().collect())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, items: &[Instance]) -> Result<()> {
        let m: BTreeMap<&str, &Instance> = items.iter().map(|i| (i.name.as_str(), i)).collect();
        crate::store::atomic_write(&self.path, &serde_json::to_vec_pretty(&m)?)
    }
    pub fn get(&self, name: &str) -> Result<Instance> {
        self.list()?
            .into_iter()
            .find(|i| i.name == name)
            .ok_or_else(|| anyhow!("no instance named {name:?} (see `dev-team remote list`)"))
    }
    pub fn add(&self, inst: Instance, replace: bool) -> Result<()> {
        inst.validate()?;
        let mut items = self.list()?;
        if let Some(pos) = items.iter().position(|i| i.name == inst.name) {
            if !replace {
                bail!("instance {:?} exists (use --replace)", inst.name);
            }
            items[pos] = inst;
        } else {
            items.push(inst);
        }
        self.save(&items)
    }
    pub fn remove(&self, name: &str) -> Result<bool> {
        let mut items = self.list()?;
        let n = items.len();
        items.retain(|i| i.name != name);
        let removed = items.len() != n;
        if removed {
            self.save(&items)?;
        }
        Ok(removed)
    }
}

// ------------------------------------------------------------------ session transfer

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionBundle {
    pub version: u32,
    pub meta: SessionMeta,
    pub messages: Vec<Message>,
}

pub fn export_session(store: &SessionStore, prefix: &str) -> Result<SessionBundle> {
    let id = store.resolve(prefix)?;
    Ok(SessionBundle {
        version: 1,
        meta: store.meta(&id)?,
        messages: store.load(&id)?,
    })
}

/// Import a bundle; a colliding id gets a fresh one. The backend session id is dropped (it is
/// meaningless on another host) and the cwd is kept only if it exists here, else `cwd_fallback`.
pub fn import_session(
    store: &SessionStore,
    b: SessionBundle,
    cwd_fallback: &Path,
) -> Result<String> {
    if b.version != 1 {
        bail!("unsupported session bundle version {}", b.version);
    }
    let mut meta = b.meta;
    if store.meta(&meta.id).is_ok() {
        meta.id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    }
    meta.backend_session_id = None;
    meta.closed = false;
    if !meta.cwd.is_dir() {
        meta.cwd = cwd_fallback.to_path_buf();
    }
    store.save_meta(&meta)?; // validates the id
    store.append(&meta.id, &b.messages)?;
    Ok(meta.id)
}

// ------------------------------------------------------------------ execution

fn ssh_program() -> String {
    std::env::var("DEV_TEAM_SSH").unwrap_or_else(|_| "ssh".into())
}

fn run_ssh(argv: &[String], stdin: Option<Vec<u8>>, capture: bool) -> Result<(i32, Vec<u8>)> {
    let mut c = Command::new(ssh_program());
    c.args(argv);
    c.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    c.stdout(if capture {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    let mut child = c.spawn().context("failed to start ssh")?;
    if let Some(data) = stdin {
        let mut si = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let w = std::thread::spawn(move || {
            let _ = si.write_all(&data);
        });
        let mut out = Vec::new();
        if let Some(mut so) = child.stdout.take() {
            so.read_to_end(&mut out)?;
        }
        let _ = w.join();
        let st = child.wait()?;
        return Ok((st.code().unwrap_or(-1), out));
    }
    let mut out = Vec::new();
    if capture {
        if let Some(mut so) = child.stdout.take() {
            so.read_to_end(&mut out)?;
        }
    }
    let st = child.wait()?;
    Ok((st.code().unwrap_or(-1), out))
}

// ------------------------------------------------------------------ CLI

#[derive(Subcommand, Debug)]
pub enum RemoteCmd {
    /// Register a remote dev-team host (ssh, or EC2 via SSM).
    Add {
        name: String,
        /// ssh host, or EC2 instance id with `--method ssm`.
        host: String,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        identity: Option<String>,
        #[arg(long, default_value = "dev-team")]
        bin: String,
        #[arg(long, default_value = "ssh")]
        method: String,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        profile: Option<String>,
        /// Remote loopback gateway port for tunnels.
        #[arg(long, default_value_t = DEFAULT_REMOTE_PORT)]
        remote_port: u16,
        #[arg(long)]
        replace: bool,
    },
    /// List registered instances.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Forget an instance.
    Remove { name: String },
    /// Run `dev-team run <prompt>` on the instance.
    Run {
        name: String,
        #[arg(long, short)]
        agent: Option<String>,
        #[arg(long, short)]
        session: Option<String>,
        #[arg(long)]
        dry_run: bool,
        prompt: Vec<String>,
    },
    /// Run any dev-team subcommand on the instance (`remote exec box -- sessions list`).
    Exec {
        name: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Show remote version and status.
    Status {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Forward a local loopback port to the instance's gateway (foreground until ctrl-c).
    Tunnel {
        name: String,
        #[arg(long, default_value_t = DEFAULT_REMOTE_PORT)]
        local_port: u16,
        #[arg(long)]
        dry_run: bool,
    },
    /// Send a local session to the instance.
    Push {
        name: String,
        session: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Fetch a session from the instance into the local store.
    Pull {
        name: String,
        session: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Internal: print a session bundle (JSON) to stdout.
    #[command(hide = true)]
    ExportSession { session: String },
    /// Internal: read a session bundle (JSON) from stdin and import it.
    #[command(hide = true)]
    ImportSession,
}

fn print_dry(argv: &[String]) -> String {
    let mut w = vec![ssh_program()];
    w.extend(argv.iter().map(|a| shell_quote(a)));
    w.join(" ")
}

pub fn run_cmd(cmd: RemoteCmd, cwd: &Path) -> Result<()> {
    run_with(
        cmd,
        &Registry::default_location(),
        &SessionStore::default_location(),
        cwd,
    )
}

pub fn run_with(cmd: RemoteCmd, reg: &Registry, store: &SessionStore, cwd: &Path) -> Result<()> {
    // Exec-style verbs: build argv, then print it (dry run) or run it.
    let fwd = |name: &str, args: Vec<String>, dry: bool| -> Result<()> {
        let argv = reg.get(name)?.command_argv(&args);
        if dry {
            println!("{}", print_dry(&argv));
            return Ok(());
        }
        let (code, _) = run_ssh(&argv, None, false)?;
        if code != 0 {
            bail!("remote command exited with status {code}");
        }
        Ok(())
    };
    match cmd {
        RemoteCmd::Add {
            name,
            host,
            user,
            port,
            identity,
            bin,
            method,
            region,
            profile,
            remote_port,
            replace,
        } => {
            reg.add(
                Instance {
                    name: name.clone(),
                    host,
                    user,
                    port,
                    identity,
                    bin,
                    method,
                    region,
                    profile,
                    remote_port,
                },
                replace,
            )?;
            println!("added instance {name}");
        }
        RemoteCmd::List { json } => {
            let items = reg.list()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("no instances (add one with `dev-team remote add <name> <host>`)");
            } else {
                for i in items {
                    println!("{:<16} {:<4} {}", i.name, i.method, i.target());
                }
            }
        }
        RemoteCmd::Remove { name } => {
            if !reg.remove(&name)? {
                bail!("no instance named {name:?}");
            }
            println!("removed instance {name}");
        }
        RemoteCmd::Run {
            name,
            agent,
            session,
            dry_run,
            prompt,
        } => {
            let mut args = vec!["run".to_string()];
            if let Some(a) = agent {
                args.extend(["--agent".into(), a]);
            }
            if let Some(s) = session {
                args.extend(["--session".into(), s]);
            }
            args.push("--".into());
            args.push(prompt.join(" "));
            fwd(&name, args, dry_run)?;
        }
        RemoteCmd::Exec {
            name,
            dry_run,
            args,
        } => fwd(&name, args, dry_run)?,
        RemoteCmd::Status { name, dry_run } => fwd(&name, vec!["status".into()], dry_run)?,
        RemoteCmd::Tunnel {
            name,
            local_port,
            dry_run,
        } => {
            let argv = reg.get(&name)?.tunnel_argv(local_port);
            if dry_run {
                println!("{}", print_dry(&argv));
                return Ok(());
            }
            eprintln!("tunnel {name}: http://127.0.0.1:{local_port} (ctrl-c to stop)");
            let (code, _) = run_ssh(&argv, None, false)?;
            if code != 0 {
                bail!("ssh tunnel exited with status {code}");
            }
        }
        RemoteCmd::Push {
            name,
            session,
            dry_run,
        } => {
            let bundle = export_session(store, &session)?;
            let argv = reg
                .get(&name)?
                .command_argv(&["remote".into(), "import-session".into()]);
            if dry_run {
                println!("{}", print_dry(&argv));
                return Ok(());
            }
            let (code, out) = run_ssh(&argv, Some(serde_json::to_vec(&bundle)?), true)?;
            if code != 0 {
                bail!("remote import failed with status {code}");
            }
            print!("{}", String::from_utf8_lossy(&out));
        }
        RemoteCmd::Pull {
            name,
            session,
            dry_run,
        } => {
            let argv =
                reg.get(&name)?
                    .command_argv(&["remote".into(), "export-session".into(), session]);
            if dry_run {
                println!("{}", print_dry(&argv));
                return Ok(());
            }
            let (code, out) = run_ssh(&argv, None, true)?;
            if code != 0 {
                bail!("remote export failed with status {code}");
            }
            let bundle: SessionBundle = serde_json::from_slice(&out)
                .context("remote returned an invalid session bundle")?;
            let id = import_session(store, bundle, cwd)?;
            println!("pulled session {id}");
        }
        RemoteCmd::ExportSession { session } => {
            println!(
                "{}",
                serde_json::to_string(&export_session(store, &session)?)?
            );
        }
        RemoteCmd::ImportSession => {
            let mut buf = Vec::new();
            std::io::stdin().take(256 << 20).read_to_end(&mut buf)?;
            let bundle: SessionBundle =
                serde_json::from_slice(&buf).context("invalid session bundle")?;
            let id = import_session(store, bundle, cwd)?;
            println!("imported session {id}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(name: &str, host: &str) -> Instance {
        Instance {
            name: name.into(),
            host: host.into(),
            user: None,
            port: None,
            identity: None,
            bin: "dev-team".into(),
            method: "ssh".into(),
            region: None,
            profile: None,
            remote_port: 8787,
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("run"), "run");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$(x);y"), "'$(x);y'");
    }

    #[test]
    fn validation_blocks_option_injection() {
        assert!(inst("ok", "box.example.com").validate().is_ok());
        assert!(inst("ok", "-oProxyCommand=x").validate().is_err());
        assert!(inst("ok", "a b").validate().is_err());
        assert!(inst("bad name", "h").validate().is_err());
        let mut i = inst("ok", "h");
        i.user = Some("-x".into());
        assert!(i.validate().is_err());
        let mut i = inst("ok", "h");
        i.bin = "dev-team; rm".into();
        assert!(i.validate().is_err());
        let mut s = inst("ec2", "box");
        s.method = "ssm".into();
        assert!(s.validate().is_err());
        s.host = "i-0123456789abcdef0".into();
        assert!(s.validate().is_ok());
    }

    #[test]
    fn command_argv_quotes_remote_words() {
        let mut i = inst("b", "host");
        i.user = Some("me".into());
        i.port = Some(2222);
        let a = i.command_argv(&["run".into(), "--".into(), "echo 'hi'; ls".into()]);
        assert_eq!(a.last().unwrap(), "dev-team run -- 'echo '\\''hi'\\''; ls'");
        assert!(a.contains(&"me@host".to_string()));
        let p = a.iter().position(|x| x == "-p").unwrap();
        assert_eq!(a[p + 1], "2222");
        assert!(a.contains(&"BatchMode=yes".to_string()));
    }

    #[test]
    fn ssm_uses_proxy_command_and_tunnel_is_loopback() {
        let mut i = inst("ec2", "i-0123456789abcdef0");
        i.method = "ssm".into();
        i.region = Some("us-east-1".into());
        i.profile = Some("dev".into());
        let a = i.ssh_base();
        let pc = a.iter().find(|x| x.starts_with("ProxyCommand=")).unwrap();
        assert!(pc.contains("--target i-0123456789abcdef0"));
        assert!(pc.contains("--region us-east-1") && pc.contains("--profile dev"));
        let t = i.tunnel_argv(9000);
        let l = t.iter().position(|x| x == "-L").unwrap();
        assert_eq!(t[l + 1], "127.0.0.1:9000:127.0.0.1:8787");
        assert!(t.contains(&"-N".to_string()));
    }

    #[test]
    fn registry_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let r = Registry::new(d.path().join("instances.json"));
        assert!(r.list().unwrap().is_empty());
        r.add(inst("a", "h1"), false).unwrap();
        r.add(inst("b", "h2"), false).unwrap();
        assert!(r.add(inst("a", "h3"), false).is_err());
        r.add(inst("a", "h3"), true).unwrap();
        assert_eq!(r.get("a").unwrap().host, "h3");
        assert_eq!(r.list().unwrap().len(), 2);
        assert!(r.remove("a").unwrap());
        assert!(!r.remove("a").unwrap());
        assert!(r.get("a").is_err());
        assert!(r.add(inst("-bad", "h"), false).is_err());
    }

    #[test]
    fn session_bundle_roundtrip_and_collision() {
        let d = tempfile::tempdir().unwrap();
        let src = SessionStore::new(d.path().join("src"));
        let dst = SessionStore::new(d.path().join("dst"));
        let m = src.create("default", "bedrock", d.path()).unwrap();
        src.append(&m.id, &[Message::user_text("hello")]).unwrap();
        let b = export_session(&src, &m.id[..6]).unwrap();
        let json = serde_json::to_vec(&b).unwrap();
        let b2: SessionBundle = serde_json::from_slice(&json).unwrap();
        let id = import_session(&dst, b2, d.path()).unwrap();
        assert_eq!(id, m.id);
        assert_eq!(dst.load(&id).unwrap().len(), 1);
        let b3: SessionBundle = serde_json::from_slice(&json).unwrap();
        let id2 = import_session(&dst, b3, d.path()).unwrap();
        assert_ne!(id2, id);
        let mut bad: SessionBundle = serde_json::from_slice(&json).unwrap();
        bad.version = 9;
        assert!(import_session(&dst, bad, d.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn fake_ssh_receives_argv_and_stdin() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("fakessh");
        let log = d.path().join("log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncat >> {}\n",
                log.display(),
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let argv = inst("a", "host").command_argv(&["status".into()]);
        std::env::set_var("DEV_TEAM_SSH", &script);
        let (code, _) = run_ssh(&argv, Some(b"PAYLOAD".to_vec()), true).unwrap();
        std::env::remove_var("DEV_TEAM_SSH");
        assert_eq!(code, 0);
        let got = std::fs::read_to_string(&log).unwrap();
        assert!(got.contains("host\ndev-team status\n"), "{got}");
        assert!(got.ends_with("PAYLOAD"));
    }
}
