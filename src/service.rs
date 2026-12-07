//! `dev-team service`: render and install a launchd agent (macOS) or systemd user unit (Linux)
//! that keeps `dev-team gateway` running. Installing only writes the unit file; the command to
//! activate it is printed rather than executed.
use anyhow::{bail, Context, Result};
use clap::{Subcommand, ValueEnum};
use std::path::{Path, PathBuf};

pub const LABEL: &str = "com.workiva.dev-team";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Flavor {
    Launchd,
    Systemd,
}

impl Flavor {
    pub fn detect() -> Self {
        if cfg!(target_os = "macos") {
            Flavor::Launchd
        } else {
            Flavor::Systemd
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum ServiceCmd {
    /// Print the unit file without writing it.
    Print(Opts),
    /// Write the unit file to the per-user service directory.
    Install(Opts),
    /// Remove the unit file written by `install`.
    Uninstall {
        #[arg(long, value_enum)]
        flavor: Option<Flavor>,
    },
    /// Start the installed service (launchctl / systemctl --user).
    Start(CtlOpts),
    /// Stop the installed service.
    Stop(CtlOpts),
    /// Show whether the service is loaded and running.
    Status(CtlOpts),
    /// Restart the installed service.
    Restart(CtlOpts),
}

#[derive(clap::Args, Debug)]
pub struct CtlOpts {
    #[arg(long, value_enum)]
    pub flavor: Option<Flavor>,
    /// Print the command instead of running it.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Start,
    Stop,
    Status,
    Restart,
}

/// The service-manager command for `verb` (program first). `uid` is the numeric user id.
pub fn ctl_command(f: Flavor, verb: Verb, unit: &Path, uid: &str) -> Vec<String> {
    let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match (f, verb) {
        (Flavor::Launchd, Verb::Start) => {
            v(&["launchctl", "load", "-w", &unit.display().to_string()])
        }
        (Flavor::Launchd, Verb::Stop) => v(&["launchctl", "unload", &unit.display().to_string()]),
        (Flavor::Launchd, Verb::Status) => v(&["launchctl", "list", LABEL]),
        (Flavor::Launchd, Verb::Restart) => v(&[
            "launchctl",
            "kickstart",
            "-k",
            &format!("gui/{uid}/{LABEL}"),
        ]),
        (Flavor::Systemd, Verb::Start) => v(&["systemctl", "--user", "start", "dev-team"]),
        (Flavor::Systemd, Verb::Stop) => v(&["systemctl", "--user", "stop", "dev-team"]),
        (Flavor::Systemd, Verb::Status) => {
            v(&["systemctl", "--user", "status", "dev-team", "--no-pager"])
        }
        (Flavor::Systemd, Verb::Restart) => v(&["systemctl", "--user", "restart", "dev-team"]),
    }
}

/// True when a unit file written by `install` exists for this platform.
pub fn installed() -> bool {
    dirs_home()
        .map(|h| unit_path(Flavor::detect(), &h).exists())
        .unwrap_or(false)
}

fn ctl(o: CtlOpts, verb: Verb) -> Result<String> {
    let f = o.flavor.unwrap_or_else(Flavor::detect);
    let unit = unit_path(f, &dirs_home()?);
    if !unit.exists() {
        bail!(
            "service is not installed (no unit at {}); run `dev-team service install`",
            unit.display()
        );
    }
    let uid = std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let argv = ctl_command(f, verb, &unit, &uid);
    if o.dry_run {
        return Ok(argv.join(" "));
    }
    let out = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .with_context(|| format!("run {}", argv[0]))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() && verb != Verb::Status {
        bail!("{} failed: {}", argv.join(" "), text.trim());
    }
    if verb == Verb::Status && !out.status.success() {
        return Ok(format!("not loaded\n{}", text.trim()));
    }
    Ok(text.trim().to_string())
}

#[derive(clap::Args, Debug)]
pub struct Opts {
    #[arg(long, value_enum)]
    pub flavor: Option<Flavor>,
    /// Gateway `--listen` address to bake into the unit.
    #[arg(long)]
    pub listen: Option<String>,
    /// Binary path (default: the running executable).
    #[arg(long)]
    pub bin: Option<PathBuf>,
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn render_launchd(bin: &Path, listen: Option<&str>, home: &Path, log_dir: &Path) -> String {
    // launchd gives jobs a minimal PATH and no user environment, so start through a shell that
    // widens PATH and sources the same env file the systemd unit reads.
    let mut args: Vec<String> = vec![
        "/bin/sh".into(),
        "-c".into(),
        concat!(
            "PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; ",
            "export PATH; ",
            "if [ -f \"$HOME/.config/dev-team/env\" ]; then set -a; . \"$HOME/.config/dev-team/env\"; set +a; fi; ",
            "exec \"$@\""
        )
        .into(),
        "dev-team".into(),
        bin.display().to_string(),
        "gateway".into(),
    ];
    if let Some(l) = listen {
        args.push("--listen".into());
        args.push(l.into());
    }
    let args: String = args
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml(a)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>{LABEL}</string>\n\
  <key>ProgramArguments</key>\n  <array>\n{args}  </array>\n\
  <key>EnvironmentVariables</key>\n  <dict><key>DEV_TEAM_HOME</key><string>{home}</string></dict>\n\
  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n\
  <key>ThrottleInterval</key><integer>5</integer>\n\
  <key>StandardOutPath</key><string>{out}</string>\n\
  <key>StandardErrorPath</key><string>{out}</string>\n</dict>\n</plist>\n",
        home = xml(&home.display().to_string()),
        out = xml(&log_dir.join("service.log").display().to_string()),
    )
}

/// Quote for systemd. `%` is always a specifier; in `ExecStart=` `$` also starts a variable.
fn sd_quote(s: &str, exec: bool) -> String {
    let s = s.replace('%', "%%");
    let s = if exec { s.replace('$', "$$") } else { s };
    if s.chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\')
    {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

pub fn render_systemd(bin: &Path, listen: Option<&str>, home: &Path) -> String {
    let mut exec = format!("{} gateway", sd_quote(&bin.display().to_string(), true));
    if let Some(l) = listen {
        exec += &format!(" --listen {}", sd_quote(l, true));
    }
    format!(
        "[Unit]\nDescription=dev-team gateway (scheduler)\nAfter=network-online.target\nWants=network-online.target\n\n\
[Service]\nEnvironment=DEV_TEAM_HOME={}\nEnvironmentFile=-%h/.config/dev-team/env\nExecStart={exec}\n\
Restart=on-failure\nRestartSec=5\nNoNewPrivileges=true\n\n[Install]\nWantedBy=default.target\n",
        sd_quote(&home.display().to_string(), false)
    )
}

fn unit_path(f: Flavor, user_home: &Path) -> PathBuf {
    match f {
        Flavor::Launchd => user_home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist")),
        Flavor::Systemd => user_home.join(".config/systemd/user/dev-team.service"),
    }
}

fn activate_hint(f: Flavor, p: &Path) -> String {
    match f {
        Flavor::Launchd => format!("launchctl load -w {}", p.display()),
        Flavor::Systemd => {
            "systemctl --user daemon-reload && systemctl --user enable --now dev-team".into()
        }
    }
}

fn abs_bin(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    std::path::absolute(p).with_context(|| format!("cannot make {} absolute", p.display()))
}

fn render(o: &Opts, f: Flavor) -> Result<String> {
    let bin = match &o.bin {
        Some(b) => b.clone(),
        None => std::env::current_exe().context("cannot resolve the dev-team binary")?,
    };
    // launchd and systemd both require an absolute executable path.
    let bin = abs_bin(&bin)?;
    let home = crate::paths::home();
    Ok(match f {
        Flavor::Launchd => render_launchd(&bin, o.listen.as_deref(), &home, &home.join("logs")),
        Flavor::Systemd => render_systemd(&bin, o.listen.as_deref(), &home),
    })
}

pub fn run(cmd: ServiceCmd) -> Result<String> {
    let user_home = dirs_home()?;
    match cmd {
        ServiceCmd::Print(o) => render(&o, o.flavor.unwrap_or_else(Flavor::detect)),
        ServiceCmd::Install(o) => {
            let f = o.flavor.unwrap_or_else(Flavor::detect);
            let text = render(&o, f)?;
            let p = unit_path(f, &user_home);
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            if f == Flavor::Launchd {
                std::fs::create_dir_all(crate::paths::home().join("logs"))?;
            }
            crate::store::atomic_write(&p, text.as_bytes())?;
            Ok(format!(
                "wrote {}\nactivate with: {}",
                p.display(),
                activate_hint(f, &p)
            ))
        }
        ServiceCmd::Start(o) => ctl(o, Verb::Start),
        ServiceCmd::Stop(o) => ctl(o, Verb::Stop),
        ServiceCmd::Status(o) => ctl(o, Verb::Status),
        ServiceCmd::Restart(o) => ctl(o, Verb::Restart),
        ServiceCmd::Uninstall { flavor } => {
            let f = flavor.unwrap_or_else(Flavor::detect);
            let p = unit_path(f, &user_home);
            if !p.exists() {
                bail!("no unit at {}", p.display());
            }
            std::fs::remove_file(&p)?;
            Ok(format!(
                "removed {}\n(deactivate first if it is loaded)",
                p.display()
            ))
        }
    }
}

fn dirs_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctl_commands_per_flavor() {
        let u = Path::new("/u/x.plist");
        assert_eq!(
            ctl_command(Flavor::Launchd, Verb::Restart, u, "501").join(" "),
            "launchctl kickstart -k gui/501/com.workiva.dev-team"
        );
        assert_eq!(
            ctl_command(Flavor::Launchd, Verb::Start, u, "1").join(" "),
            "launchctl load -w /u/x.plist"
        );
        assert_eq!(
            ctl_command(Flavor::Systemd, Verb::Stop, u, "1").join(" "),
            "systemctl --user stop dev-team"
        );
        assert_eq!(
            ctl_command(Flavor::Systemd, Verb::Status, u, "1")[3],
            "dev-team"
        );
    }

    #[test]
    fn launchd_has_args_and_escapes() {
        let s = render_launchd(
            Path::new("/opt/dev&team"),
            Some("127.0.0.1:8080"),
            Path::new("/h"),
            Path::new("/h/logs"),
        );
        assert!(s.contains("<string>/opt/dev&amp;team</string>"));
        assert!(s.contains("<string>--listen</string>"));
        assert!(s.contains("<key>KeepAlive</key><true/>"));
        assert!(s.contains("/h/logs/service.log"));
    }

    #[test]
    fn launchd_widens_path_and_sources_env_file() {
        let s = render_launchd(
            Path::new("/opt/dt"),
            None,
            Path::new("/h"),
            Path::new("/h/l"),
        );
        assert!(s.contains("/bin/sh") && s.contains("/opt/homebrew/bin"));
        assert!(s.contains(".config/dev-team/env"));
        assert!(s.contains("<string>/opt/dt</string>\n    <string>gateway</string>"));
    }

    #[test]
    fn relative_bin_becomes_absolute() {
        let o = Opts {
            flavor: Some(Flavor::Systemd),
            listen: None,
            bin: Some(PathBuf::from("./target/release/dev-team")),
        };
        let s = render(&o, Flavor::Systemd).unwrap();
        assert!(
            s.contains("ExecStart=/") || s.contains("ExecStart=\"/"),
            "{s}"
        );
    }

    #[test]
    fn systemd_escapes_specifiers_and_variables() {
        let s = render_systemd(Path::new("/Users/a%b/$x/dt"), None, Path::new("/h%1"));
        assert!(s.contains("ExecStart=/Users/a%%b/$$x/dt gateway"), "{s}");
        assert!(s.contains("DEV_TEAM_HOME=/h%%1"), "{s}");
    }

    #[test]
    fn systemd_quotes_paths() {
        let s = render_systemd(Path::new("/opt/my bin/dev-team"), None, Path::new("/h"));
        assert!(s.contains("ExecStart=\"/opt/my bin/dev-team\" gateway\n"));
        assert!(s.contains("WantedBy=default.target"));
    }

    #[test]
    fn unit_paths() {
        let h = Path::new("/u");
        assert!(unit_path(Flavor::Launchd, h)
            .ends_with("Library/LaunchAgents/com.workiva.dev-team.plist"));
        assert!(unit_path(Flavor::Systemd, h).ends_with(".config/systemd/user/dev-team.service"));
    }
}
