//! Optional OS sandbox for `bash`: macOS `sandbox-exec` (Seatbelt), Linux `bubblewrap`.
//!
//! Tiers (ordinal, `off < standard < strict`):
//!   - `off`: nothing.
//!   - `standard`: credential directories hidden (`~/.gnupg`, `~/.config/gcloud`, `~/.azure`,
//!     `~/.docker`, the dev-team home itself) and cloud/ssh-agent secrets scrubbed from the child
//!     environment. `~/.aws`, `~/.ssh`, `~/.kube` stay reachable so git-over-ssh and the aws CLI work.
//!   - `strict`: standard + `~/.aws`, `~/.ssh`, `~/.kube`, `~/.config/gh` hidden, and filesystem
//!     writes confined to the workspace, temp dirs and tool caches.
//!
//! `network = false` additionally cuts the network. The command-text gate cannot be made complete;
//! this is the enforcement point beneath it. The plan is built from data only (`PlanInput`), so the
//! rendering is unit-testable without either tool installed.
use std::path::{Path, PathBuf};

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    #[default]
    Off,
    Standard,
    Strict,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::Off => "off",
            Tier::Standard => "standard",
            Tier::Strict => "strict",
        }
    }
}

impl std::str::FromStr for Tier {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" | "0" => Ok(Tier::Off),
            "standard" | "auto" | "on" | "true" | "1" => Ok(Tier::Standard),
            "strict" => Ok(Tier::Strict),
            o => Err(anyhow::anyhow!(
                "unknown sandbox tier `{o}` (expected off|standard|strict)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    SandboxExec(PathBuf),
    Bwrap(PathBuf),
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The backend this host can use, if any.
pub fn detect() -> Option<Backend> {
    if cfg!(target_os = "macos") {
        let p = PathBuf::from("/usr/bin/sandbox-exec");
        if p.is_file() {
            return Some(Backend::SandboxExec(p));
        }
        return which("sandbox-exec").map(Backend::SandboxExec);
    }
    if cfg!(target_os = "linux") {
        return which("bwrap").map(Backend::Bwrap);
    }
    None
}

/// Everything the renderers need; no I/O.
#[derive(Debug, Clone)]
pub struct PlanInput {
    pub tier: Tier,
    pub cwd: PathBuf,
    pub home: Option<PathBuf>,
    pub dev_team_home: PathBuf,
    /// Extra paths hidden from the child (policy `sandbox.hide`).
    pub hide: Vec<PathBuf>,
    /// Extra writable paths under `strict` (policy `sandbox.write`).
    pub write: Vec<PathBuf>,
    pub network: bool,
    /// A directory inside `dev_team_home` the child may read and write (the session's own
    /// context-file directory).
    pub open: Option<PathBuf>,
}

const STD_HIDE: &[&str] = &[".gnupg", ".config/gcloud", ".azure", ".docker"];
const STRICT_HIDE: &[&str] = &[
    ".aws",
    ".ssh",
    ".kube",
    ".config/gh",
    ".netrc",
    ".git-credentials",
];
const STRICT_WRITE: &[&str] = &[
    ".cache",
    ".cargo",
    ".rustup",
    ".npm",
    ".gradle",
    ".m2",
    "Library/Caches",
    ".local/share",
];
const TMP_DIRS: &[&str] = &[
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
    "/private/var/folders",
    "/var/folders",
];

/// Env vars removed from the child (exact names) and prefixes.
pub const SCRUB_NAMES: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "GNUPGHOME",
    "GIT_ASKPASS",
];
pub const SCRUB_PREFIXES: &[&str] = &["AWS_SECRET", "AWS_SESSION", "OAUTH"];

/// Names that are dropped from every agent-spawned child regardless of tier: the credentials the
/// process itself uses to talk to Bedrock/AWS. `pass_env` (config.toml top level, or
/// `DEV_TEAM_PASS_ENV=A,B`) opts named variables back in.
pub fn credential_names<'a>(env: impl Iterator<Item = &'a str>, pass: &[String]) -> Vec<String> {
    const EXACT: &[&str] = &[
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_SECURITY_TOKEN",
        "AWS_BEARER_TOKEN_BEDROCK",
    ];
    env.filter(|k| {
        (EXACT.contains(k) || k.starts_with("AWS_SECRET") || k.starts_with("AWS_SESSION"))
            && !pass.iter().any(|p| p == k)
    })
    .map(String::from)
    .collect()
}

fn pass_env() -> &'static Vec<String> {
    static P: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut v: Vec<String> = std::env::var("DEV_TEAM_PASS_ENV")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(a) = std::fs::read_to_string(crate::paths::config_file())
            .ok()
            .and_then(|s| s.parse::<toml::Table>().ok())
            .and_then(|t| t.get("pass_env").and_then(|v| v.as_array().cloned()))
        {
            v.extend(a.iter().filter_map(|x| x.as_str().map(String::from)));
        }
        v
    })
}

/// The credential variable names to strip from a child started now (names only, never values).
pub fn child_scrub_names() -> Vec<String> {
    let keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
    let names = credential_names(keys.iter().map(String::as_str), pass_env());
    note_dropped(&names);
    names
}

fn note_dropped(names: &[String]) {
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Ok(mut seen) = SEEN.lock() else { return };
    let fresh: Vec<&String> = names.iter().filter(|n| !seen.contains(n)).collect();
    if fresh.is_empty() {
        return;
    }
    eprintln!(
        "dev-team: withheld credential variables from agent child processes: {}",
        fresh
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    seen.extend(fresh.into_iter().cloned());
}

/// Strip the credential variables from a child about to be spawned (any tier).
pub fn scrub_credentials(c: &mut tokio::process::Command) {
    for k in child_scrub_names() {
        c.env_remove(k);
    }
}

/// Names to drop from `env` for a tier (nothing for `off`). Strict also drops `SSH_AUTH_SOCK`.
pub fn scrub_list<'a>(
    tier: Tier,
    env: impl Iterator<Item = &'a str>,
    extra_prefixes: &[String],
) -> Vec<String> {
    if tier == Tier::Off {
        return vec![];
    }
    env.filter(|k| {
        SCRUB_NAMES.contains(k)
            || SCRUB_PREFIXES.iter().any(|p| k.starts_with(p))
            || extra_prefixes
                .iter()
                .any(|p| !p.is_empty() && k.starts_with(p.as_str()))
            || (tier == Tier::Strict && *k == "SSH_AUTH_SOCK")
    })
    .map(String::from)
    .collect()
}

impl PlanInput {
    fn hidden(&self) -> Vec<PathBuf> {
        let mut v = vec![self.dev_team_home.clone()];
        if let Some(h) = &self.home {
            v.extend(STD_HIDE.iter().map(|d| h.join(d)));
            if self.tier == Tier::Strict {
                v.extend(STRICT_HIDE.iter().map(|d| h.join(d)));
            }
        }
        v.extend(self.hide.iter().cloned());
        v
    }

    fn writable(&self) -> Vec<PathBuf> {
        let mut v = vec![self.cwd.clone()];
        v.extend(TMP_DIRS.iter().map(PathBuf::from));
        if let Some(h) = &self.home {
            v.extend(STRICT_WRITE.iter().map(|d| h.join(d)));
        }
        v.extend(self.write.iter().cloned());
        v
    }
}

fn sb_quote(p: &Path) -> String {
    let s = p.to_string_lossy();
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Seatbelt profile text. Later rules win, so: broad rules first, hides last.
pub fn seatbelt_profile(i: &PlanInput) -> String {
    let mut s = String::from("(version 1)\n(allow default)\n");
    if i.tier == Tier::Strict {
        s.push_str("(deny file-write* (subpath \"/\"))\n(allow file-write*");
        for p in i.writable() {
            s.push_str(&format!(" (subpath {})", sb_quote(&p)));
        }
        s.push_str(" (literal \"/dev/null\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\"))\n");
    }
    for p in i.hidden() {
        s.push_str(&format!(
            "(deny file-read* file-write* (subpath {}))\n",
            sb_quote(&p)
        ));
    }
    if let Some(p) = &i.open {
        s.push_str(&format!(
            "(allow file-read* file-write* (subpath {}))\n",
            sb_quote(p)
        ));
    }
    if !i.network {
        s.push_str("(deny network*)\n(allow network* (local unix))\n");
    }
    s
}

/// bubblewrap argv (up to, not including, the command). `exists` decides which hide targets are
/// present (bwrap cannot mount over a missing path); `is_dir` picks tmpfs vs /dev/null overlay.
pub fn bwrap_args(
    i: &PlanInput,
    exists: &dyn Fn(&Path) -> bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Vec<String> {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = vec!["--die-with-parent".into(), "--new-session".into()];
    if i.tier == Tier::Strict {
        a.extend(["--ro-bind".into(), "/".into(), "/".into()]);
        for p in i.writable() {
            if exists(&p) {
                a.extend(["--bind".into(), s(&p), s(&p)]);
            }
        }
    } else {
        a.extend(["--bind".into(), "/".into(), "/".into()]);
    }
    a.extend([
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ]);
    for p in i.hidden() {
        if !exists(&p) {
            continue;
        }
        if is_dir(&p) {
            a.extend(["--tmpfs".into(), s(&p)]);
        } else {
            a.extend(["--ro-bind".into(), "/dev/null".into(), s(&p)]);
        }
    }
    if let Some(p) = i.open.iter().find(|p| exists(p)) {
        a.extend(["--bind".into(), s(p), s(p)]);
    }
    if !i.network {
        a.push("--unshare-net".into());
    }
    a.push("--unshare-pid".into());
    a.push("--chdir".into());
    a.push(s(&i.cwd));
    a.push("--".into());
    a
}

/// A resolved sandbox for one gate: how to wrap a shell invocation, which env to scrub.
#[derive(Debug, Clone)]
pub struct Plan {
    pub input: PlanInput,
    pub backend: Backend,
    pub scrub_prefixes: Vec<String>,
}

impl Plan {
    /// `(program, args)` that run `shell -c command` inside the sandbox.
    pub fn wrap(&self, shell: &str, command: &str) -> (String, Vec<String>) {
        match &self.backend {
            Backend::SandboxExec(p) => (
                p.to_string_lossy().into_owned(),
                vec![
                    "-p".into(),
                    seatbelt_profile(&self.input),
                    shell.into(),
                    "-c".into(),
                    command.into(),
                ],
            ),
            Backend::Bwrap(p) => {
                let mut a = bwrap_args(&self.input, &|p| p.exists(), &|p| p.is_dir());
                a.extend([shell.into(), "-c".into(), command.into()]);
                (p.to_string_lossy().into_owned(), a)
            }
        }
    }

    /// Names to remove from the child's environment.
    pub fn scrub(&self) -> Vec<String> {
        let keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        scrub_list(
            self.input.tier,
            keys.iter().map(String::as_str),
            &self.scrub_prefixes,
        )
    }
}

/// Outcome of resolving a tier on this host.
#[derive(Debug, Clone)]
pub enum Resolved {
    /// Tier `off`.
    Off,
    /// Sandbox active.
    Active(Plan),
    /// A tier is requested but this host has no backend: env scrub only, with the reason.
    Unavailable(PlanInput, String),
}

pub fn resolve(
    input: PlanInput,
    scrub_prefixes: Vec<String>,
    backend: Option<Backend>,
) -> Resolved {
    if input.tier == Tier::Off {
        return Resolved::Off;
    }
    match backend {
        Some(b) => Resolved::Active(Plan {
            input,
            backend: b,
            scrub_prefixes,
        }),
        None => Resolved::Unavailable(
            input,
            format!(
                "no OS sandbox backend on this host ({}); install {}",
                std::env::consts::OS,
                if cfg!(target_os = "linux") {
                    "bubblewrap (bwrap)"
                } else {
                    "a supported sandbox"
                }
            ),
        ),
    }
}

/// What a gate hands to the shell runner: the wrap (if a backend exists) and the env to scrub.
#[derive(Debug, Clone)]
pub struct Sandboxing {
    pub plan: Option<Plan>,
    pub scrub: Vec<String>,
}

fn warn_unavailable_once(msg: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| eprintln!("warning: sandbox requested but unavailable: {msg}; commands run unconfined (env still scrubbed)"));
}

/// Resolve a request. `Ok(None)` = tier off. When the tier is on but no backend exists the
/// command still runs with its environment scrubbed, unless `require_isolation` (policy), in which
/// case this refuses (`Err`): no silent downgrade of a mandated sandbox.
pub fn prepare(
    input: PlanInput,
    scrub_prefixes: Vec<String>,
    backend: Option<Backend>,
    require_isolation: bool,
) -> Result<Option<Sandboxing>, String> {
    let tier = input.tier;
    match resolve(input, scrub_prefixes.clone(), backend) {
        Resolved::Off => Ok(None),
        Resolved::Active(plan) => {
            let scrub = plan.scrub();
            Ok(Some(Sandboxing {
                plan: Some(plan),
                scrub,
            }))
        }
        Resolved::Unavailable(_, why) => {
            if require_isolation {
                return Err(format!("policy requires an OS sandbox but {why}"));
            }
            warn_unavailable_once(&why);
            let keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
            let scrub = scrub_list(tier, keys.iter().map(String::as_str), &scrub_prefixes);
            Ok(Some(Sandboxing { plan: None, scrub }))
        }
    }
}

tokio::task_local! {
    static ACTIVE: std::sync::Arc<Sandboxing>;
}

/// Run `fut` with `s` as the sandbox every `shell_command` inside it uses.
pub async fn scoped<F: std::future::Future>(
    s: Option<std::sync::Arc<Sandboxing>>,
    fut: F,
) -> F::Output {
    match s {
        Some(s) => ACTIVE.scope(s, fut).await,
        None => fut.await,
    }
}

/// `sh -c command` as a tokio command, wrapped and env-scrubbed when a sandbox is active.
pub fn shell_command(sh: &str, command: &str) -> tokio::process::Command {
    let active = ACTIVE.try_with(|s| s.clone()).ok();
    let mut c = match active.as_ref().and_then(|s| s.plan.as_ref()) {
        Some(plan) => {
            let (prog, args) = plan.wrap(sh, command);
            let mut c = tokio::process::Command::new(prog);
            c.args(args);
            c
        }
        None => {
            let mut c = tokio::process::Command::new(sh);
            c.arg("-c").arg(command);
            c
        }
    };
    scrub_credentials(&mut c);
    if let Some(s) = &active {
        for k in &s.scrub {
            c.env_remove(k);
        }
    }
    c
}

/// Tier used when neither `DEV_TEAM_SANDBOX` nor config.toml names one: `standard` when this
/// host has a sandbox backend, else `off` (credentials are still scrubbed from children).
pub fn default_tier() -> Tier {
    if cfg!(test) || detect().is_none() {
        Tier::Off
    } else {
        Tier::Standard
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(tier: Tier, network: bool) -> PlanInput {
        PlanInput {
            tier,
            cwd: "/work/proj".into(),
            home: Some("/home/u".into()),
            dev_team_home: "/home/u/.dev-team".into(),
            hide: vec!["/secret".into()],
            write: vec!["/data/out".into()],
            network,
            open: None,
        }
    }

    #[test]
    fn the_open_dir_is_reachable_after_the_home_is_hidden() {
        let mut i = input(Tier::Standard, true);
        i.open = Some("/home/u/.dev-team/scratch/ctx/s1".into());
        let p = seatbelt_profile(&i);
        let hide = p
            .find("(deny file-read* file-write* (subpath \"/home/u/.dev-team\"))")
            .unwrap();
        let open = p
            .find("(allow file-read* file-write* (subpath \"/home/u/.dev-team/scratch/ctx/s1\"))")
            .unwrap();
        assert!(hide < open, "later rules win in SBPL");
        let a = bwrap_args(&i, &|_| true, &|_| true);
        let tmpfs = a.iter().position(|x| x == "--tmpfs").unwrap();
        let bind = a
            .iter()
            .rposition(|x| x == "/home/u/.dev-team/scratch/ctx/s1")
            .unwrap();
        assert!(tmpfs < bind);
    }

    #[test]
    fn tier_parse_and_order() {
        assert!(Tier::Off < Tier::Standard && Tier::Standard < Tier::Strict);
        assert_eq!("Strict".parse::<Tier>().unwrap(), Tier::Strict);
        assert_eq!("auto".parse::<Tier>().unwrap(), Tier::Standard);
        assert!("loose".parse::<Tier>().is_err());
    }

    #[test]
    fn seatbelt_standard_hides_creds_not_ssh() {
        let p = seatbelt_profile(&input(Tier::Standard, true));
        assert!(p.contains("(allow default)"));
        assert!(p.contains("(subpath \"/home/u/.gnupg\")"));
        assert!(p.contains("(subpath \"/home/u/.dev-team\")"));
        assert!(p.contains("(subpath \"/secret\")"));
        assert!(!p.contains("/home/u/.ssh"));
        assert!(!p.contains("deny file-write* (subpath \"/\")"));
        assert!(!p.contains("network"));
    }

    #[test]
    fn seatbelt_strict_confines_writes_and_hides_last() {
        let p = seatbelt_profile(&input(Tier::Strict, false));
        let deny_all = p.find("(deny file-write* (subpath \"/\"))").unwrap();
        let allow = p
            .find("(allow file-write* (subpath \"/work/proj\")")
            .unwrap();
        let hide = p.find("(subpath \"/home/u/.ssh\")").unwrap();
        assert!(deny_all < allow && allow < hide, "later rules win in SBPL");
        assert!(p.contains("/data/out") && p.contains("/private/tmp"));
        assert!(p.contains("(deny network*)"));
    }

    #[test]
    fn bwrap_args_standard_and_strict() {
        let exists = |p: &Path| !p.starts_with("/home/u/.azure");
        let dir = |p: &Path| !p.ends_with(".netrc");
        let a = bwrap_args(&input(Tier::Standard, true), &exists, &dir);
        let j = a.join(" ");
        assert!(j.contains("--bind / /"));
        assert!(j.contains("--tmpfs /home/u/.gnupg"));
        assert!(!j.contains(".azure"), "missing paths are skipped");
        assert!(!j.contains("--unshare-net"));
        assert!(j.ends_with("--chdir /work/proj --"));
        let a = bwrap_args(&input(Tier::Strict, false), &exists, &dir);
        let j = a.join(" ");
        assert!(j.contains("--ro-bind / /"));
        assert!(j.contains("--bind /work/proj /work/proj"));
        assert!(j.contains("--tmpfs /home/u/.ssh"));
        assert!(j.contains("--ro-bind /dev/null /home/u/.netrc"));
        assert!(j.contains("--unshare-net"));
    }

    #[test]
    fn wrap_and_resolve() {
        assert!(matches!(
            resolve(
                input(Tier::Off, true),
                vec![],
                Some(Backend::Bwrap("/usr/bin/bwrap".into()))
            ),
            Resolved::Off
        ));
        assert!(matches!(
            resolve(input(Tier::Standard, true), vec![], None),
            Resolved::Unavailable(..)
        ));
        let Resolved::Active(plan) = resolve(
            input(Tier::Standard, true),
            vec![],
            Some(Backend::SandboxExec("/usr/bin/sandbox-exec".into())),
        ) else {
            panic!()
        };
        let (prog, args) = plan.wrap("bash", "echo hi");
        assert_eq!(prog, "/usr/bin/sandbox-exec");
        assert_eq!(&args[0], "-p");
        assert_eq!(&args[2..], ["bash", "-c", "echo hi"]);
    }

    #[test]
    fn scrub_rules() {
        let env = [
            "PATH",
            "AWS_ACCESS_KEY_ID",
            "AWS_SESSION_EXPIRATION",
            "AWS_REGION",
            "SSH_AUTH_SOCK",
            "MYCO_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
        ];
        let std = scrub_list(Tier::Standard, env.iter().copied(), &["MYCO_".into()]);
        assert!(std.contains(&"AWS_ACCESS_KEY_ID".to_string()));
        assert!(std.contains(&"AWS_SESSION_EXPIRATION".to_string()));
        assert!(std.contains(&"MYCO_TOKEN".to_string()));
        assert!(std.contains(&"AWS_BEARER_TOKEN_BEDROCK".to_string()));
        assert!(!std.contains(&"AWS_REGION".to_string()));
        assert!(!std.contains(&"SSH_AUTH_SOCK".to_string()));
        let strict = scrub_list(Tier::Strict, env.iter().copied(), &[]);
        assert!(strict.contains(&"SSH_AUTH_SOCK".to_string()));
        assert!(scrub_list(Tier::Off, env.iter().copied(), &[]).is_empty());
    }

    #[test]
    fn credentials_always_scrubbed_with_optout() {
        let env = [
            "PATH",
            "AWS_ACCESS_KEY_ID",
            "AWS_SESSION_TOKEN",
            "AWS_REGION",
            "AWS_PROFILE",
        ];
        let n = credential_names(env.iter().copied(), &[]);
        assert_eq!(n, ["AWS_ACCESS_KEY_ID", "AWS_SESSION_TOKEN"]);
        let n = credential_names(env.iter().copied(), &["AWS_SESSION_TOKEN".into()]);
        assert_eq!(n, ["AWS_ACCESS_KEY_ID"]);
    }

    #[tokio::test]
    async fn shell_command_hides_bedrock_token_at_tier_off() {
        std::env::set_var("AWS_BEARER_TOKEN_BEDROCK", "sekrit-value");
        let out = shell_command("sh", "echo \"[${AWS_BEARER_TOKEN_BEDROCK}]\"")
            .output()
            .await
            .unwrap();
        std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "[]");
    }

    /// Real macOS check: the profile parses and a hidden directory is unreadable.
    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_really_hides_a_directory() {
        let Some(Backend::SandboxExec(p)) = detect() else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let base = d.path().canonicalize().unwrap();
        let hidden = base.join("hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("f"), "secret").unwrap();
        let open = base.join("open");
        std::fs::write(&open, "ok").unwrap();
        let inp = PlanInput {
            tier: Tier::Standard,
            cwd: base.clone(),
            home: None,
            dev_team_home: hidden.clone(),
            hide: vec![],
            write: vec![],
            network: true,
            open: None,
        };
        let plan = Plan {
            input: inp,
            backend: Backend::SandboxExec(p),
            scrub_prefixes: vec![],
        };
        let run = |cmd: &str| {
            let (prog, args) = plan.wrap("/bin/sh", cmd);
            std::process::Command::new(prog)
                .args(args)
                .output()
                .unwrap()
        };
        let ok = run(&format!("cat {}", open.display()));
        if !ok.status.success() {
            // sandbox-exec unusable here (nested sandbox / CI); nothing to assert.
            return;
        }
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "ok");
        let denied = run(&format!("cat {}/f", hidden.display()));
        assert!(!denied.status.success());
    }
}
