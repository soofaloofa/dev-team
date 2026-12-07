//! Finding, launching and reusing a Chromium-family browser with remote debugging on loopback.
//! A launched browser outlives the process that started it (so tabs and logins survive between
//! `dev-team` invocations); `dev-team browser stop` ends it.
use super::settings::{browser_dir, profile_dir, Settings};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAC: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
];
/// Windows install roots (`%ProgramFiles%`, `%ProgramFiles(x86)%`, `%LocalAppData%`) searched for
/// Chrome first and Edge only when no Chrome is installed.
pub fn windows_candidates(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for tail in [
        "Google/Chrome/Application/chrome.exe",
        "Chromium/Application/chrome.exe",
        "Microsoft/Edge/Application/msedge.exe",
    ] {
        for r in roots {
            v.push(r.join(tail));
        }
    }
    v
}

fn windows_roots() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"]
        .iter()
        .filter_map(|k| std::env::var_os(k).map(PathBuf::from))
        .collect()
}

/// DevToolsActivePort of the user's own Chrome (their default profile directory).
pub fn user_chrome_port_file(home: &Path, local_app_data: Option<&Path>) -> PathBuf {
    if let Some(l) = local_app_data {
        return l.join("Google/Chrome/User Data/DevToolsActivePort");
    }
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Google/Chrome/DevToolsActivePort")
    } else {
        home.join(".config/google-chrome/DevToolsActivePort")
    }
}

/// The DevTools endpoint of the user's own Chrome, when remote debugging is switched on there.
pub fn user_chrome_endpoint() -> Option<String> {
    let home = dirs_home()?;
    let local = std::env::var_os("LocalAppData").map(PathBuf::from);
    let f = user_chrome_port_file(&home, local.as_deref());
    parse_active_port(&std::fs::read_to_string(f).ok()?)
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

const NAMES: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "chrome",
];

/// The configured browser binary, else the first Chromium-family browser found.
pub fn discover(s: &Settings) -> Option<PathBuf> {
    if let Some(c) = &s.chrome {
        return c.is_file().then(|| c.clone());
    }
    for p in MAC {
        if Path::new(p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    for p in windows_candidates(&windows_roots()) {
        if p.is_file() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for n in NAMES {
            let c = dir.join(n);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

/// The browser arguments for a launch (pure, so it is testable).
pub fn launch_args(profile: &Path, headless: bool) -> Vec<String> {
    let mut a = vec![
        "--remote-debugging-port=0".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-background-networking".into(),
        "--disable-sync".into(),
        "--disable-extensions".into(),
        "--password-store=basic".into(),
    ];
    if headless {
        a.push("--headless=new".into());
    }
    a.push("about:blank".into());
    a
}

/// Parse a `DevToolsActivePort` file (port line, then browser websocket path).
pub fn parse_active_port(text: &str) -> Option<String> {
    let mut l = text.lines();
    let port: u16 = l.next()?.trim().parse().ok()?;
    let path = l.next()?.trim();
    path.starts_with('/')
        .then(|| format!("ws://127.0.0.1:{port}{path}"))
}

fn pid_file() -> PathBuf {
    browser_dir().join("chrome.pid")
}

/// An already-launched browser of ours that still answers, if any.
pub async fn running_endpoint() -> Option<String> {
    let text = std::fs::read_to_string(profile_dir().join("DevToolsActivePort")).ok()?;
    let ws = parse_active_port(&text)?;
    let (hp, _) = super::ws::parse_ws_url(&ws).ok()?;
    super::ws::http_get(&hp, "/json/version").await.ok()?;
    Some(ws)
}

/// Resolve the endpoint to drive: the configured one, our running browser, or a fresh launch.
pub async fn ensure_endpoint(s: &Settings) -> Result<String> {
    if let Some(u) = &s.cdp_url {
        return Ok(u.clone());
    }
    if s.attach_user_chrome {
        return user_chrome_endpoint().context(
            "browser.choice = \"user_chrome\": no DevToolsActivePort in your Chrome profile; open chrome://inspect/#remote-debugging and allow remote debugging",
        );
    }
    if let Some(e) = running_endpoint().await {
        return Ok(e);
    }
    let bin = discover(s).context(
        "no Chrome/Chromium found: install one, set [browser] chrome = \"/path\", or point [browser] cdp_url at a running browser",
    )?;
    launch(&bin, s.headless).await
}

pub async fn launch(bin: &Path, headless: bool) -> Result<String> {
    let profile = profile_dir();
    std::fs::create_dir_all(&profile)?;
    let _ = std::fs::remove_file(profile.join("DevToolsActivePort"));
    let child = tokio::process::Command::new(bin)
        .args(launch_args(&profile, headless))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .with_context(|| format!("starting {}", bin.display()))?;
    if let Some(pid) = child.id() {
        let _ = crate::store::atomic_write(&pid_file(), pid.to_string().as_bytes());
    }
    for _ in 0..150 {
        if let Ok(t) = std::fs::read_to_string(profile.join("DevToolsActivePort")) {
            if let Some(ws) = parse_active_port(&t) {
                return Ok(ws);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("the browser did not publish a DevTools port within 15s")
}

/// Stop the browser we launched. Returns whether anything was running.
pub async fn stop() -> Result<bool> {
    let mut stopped = false;
    if let Some(ws) = running_endpoint().await {
        if let Ok(c) = super::cdp::Cdp::connect(&ws).await {
            let _ = c.call("Browser.close", serde_json::json!({}), None).await;
            stopped = true;
        }
    }
    if let Ok(t) = std::fs::read_to_string(pid_file()) {
        if let Ok(pid) = t.trim().parse::<u32>() {
            #[cfg(unix)]
            if !stopped {
                // Only signal a pid we recorded ourselves, and only if the profile is still ours.
                if profile_dir().join("DevToolsActivePort").exists() {
                    let _ = std::process::Command::new("kill")
                        .arg(pid.to_string())
                        .status();
                    stopped = true;
                }
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
        let _ = std::fs::remove_file(pid_file());
    }
    let _ = std::fs::remove_file(profile_dir().join("DevToolsActivePort"));
    Ok(stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_is_only_after_every_chrome_on_windows() {
        let c = windows_candidates(&[PathBuf::from("C:/PF"), PathBuf::from("C:/Local")]);
        let edge = c.iter().position(|p| p.ends_with("msedge.exe")).unwrap();
        let last_chrome = c
            .iter()
            .rposition(|p| p.to_string_lossy().contains("Google"))
            .unwrap();
        assert!(last_chrome < edge);
    }

    #[test]
    fn user_chrome_port_file_per_platform() {
        let w = user_chrome_port_file(Path::new("/h"), Some(Path::new("C:/L")));
        assert!(w.ends_with("Chrome/User Data/DevToolsActivePort"));
        let u = user_chrome_port_file(Path::new("/h"), None);
        assert!(u.starts_with("/h") && u.ends_with("DevToolsActivePort"));
    }

    #[test]
    fn active_port_parsing() {
        assert_eq!(
            parse_active_port("9222\n/devtools/browser/abc\n").as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/abc")
        );
        assert_eq!(parse_active_port("x\n/p"), None);
        assert_eq!(parse_active_port("9222\nnopath"), None);
        assert_eq!(parse_active_port(""), None);
    }

    #[test]
    fn args_bind_loopback_with_private_profile() {
        let a = launch_args(Path::new("/p"), true);
        assert!(a.contains(&"--remote-debugging-address=127.0.0.1".to_string()));
        assert!(a.contains(&"--user-data-dir=/p".to_string()));
        assert!(a.contains(&"--headless=new".to_string()));
        assert!(!launch_args(Path::new("/p"), false)
            .iter()
            .any(|x| x.starts_with("--headless")));
    }

    #[test]
    fn configured_chrome_must_exist() {
        let s = Settings {
            chrome: Some("/nonexistent/chrome".into()),
            ..Settings::default()
        };
        assert_eq!(discover(&s), None);
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("chrome");
        std::fs::write(&f, "").unwrap();
        let s = Settings {
            chrome: Some(f.clone()),
            ..Settings::default()
        };
        assert_eq!(discover(&s), Some(f));
    }
}
