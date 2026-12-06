//! Browser settings: the `[browser]` table of `~/.dev-team/config.toml` plus environment
//! overrides. Read independently of `Config` so the browser stream owns its own knobs.
use super::urlgate::LocalOrigins;
use std::path::PathBuf;

/// The dev-team gateway's default port; browsing it is always refused.
pub const DEFAULT_GATEWAY_PORT: u16 = 7878;

#[derive(Debug, Clone)]
pub struct Settings {
    /// `Some(false)` switches the tool off; `None` means "on when a browser is reachable".
    pub enabled: Option<bool>,
    /// `ws://` or `http://` DevTools endpoint of an already-running browser.
    pub cdp_url: Option<String>,
    pub chrome: Option<PathBuf>,
    pub headless: bool,
    pub local_origins: Vec<String>,
    pub refuse_ports: Vec<u16>,
    pub max_tabs: usize,
    /// Browser ops allowed per session (the run budget).
    pub max_ops: u32,
    pub resolve_dns: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: None,
            cdp_url: None,
            chrome: None,
            headless: true,
            local_origins: Vec::new(),
            refuse_ports: vec![DEFAULT_GATEWAY_PORT],
            max_tabs: 8,
            max_ops: 200,
            resolve_dns: true,
        }
    }
}

fn truthy(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

impl Settings {
    pub fn load() -> Self {
        let text = std::fs::read_to_string(crate::paths::config_file()).unwrap_or_default();
        let mut s = Self::from_toml(&text);
        s.apply_env(|k| std::env::var(k).ok());
        s
    }

    pub fn from_toml(text: &str) -> Self {
        let mut s = Self::default();
        let Ok(v) = text.parse::<toml::Table>() else {
            return s;
        };
        let Some(b) = v.get("browser").and_then(|b| b.as_table()) else {
            return s;
        };
        s.enabled = b.get("enabled").and_then(|x| x.as_bool());
        s.cdp_url = b.get("cdp_url").and_then(|x| x.as_str()).map(String::from);
        s.chrome = b.get("chrome").and_then(|x| x.as_str()).map(PathBuf::from);
        if let Some(h) = b.get("headless").and_then(|x| x.as_bool()) {
            s.headless = h;
        }
        if let Some(a) = b.get("local_origins").and_then(|x| x.as_array()) {
            s.local_origins = a
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
        }
        if let Some(a) = b.get("refuse_ports").and_then(|x| x.as_array()) {
            s.refuse_ports
                .extend(a.iter().filter_map(|x| x.as_integer()).map(|p| p as u16));
        }
        if let Some(n) = b.get("max_tabs").and_then(|x| x.as_integer()) {
            s.max_tabs = (n.max(1)) as usize;
        }
        if let Some(n) = b.get("max_ops").and_then(|x| x.as_integer()) {
            s.max_ops = n.max(1) as u32;
        }
        if let Some(r) = b.get("resolve_dns").and_then(|x| x.as_bool()) {
            s.resolve_dns = r;
        }
        s
    }

    /// DEV_TEAM_BROWSER, DEV_TEAM_BROWSER_CDP, DEV_TEAM_CHROME, DEV_TEAM_BROWSER_HEADED,
    /// DEV_TEAM_BROWSER_LOCAL_ORIGINS (comma list), DEV_TEAM_GATEWAY_PORT.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        let nz = |k: &str| get(k).filter(|v| !v.is_empty());
        if let Some(v) = nz("DEV_TEAM_BROWSER") {
            self.enabled = Some(truthy(&v));
        }
        if let Some(v) = nz("DEV_TEAM_BROWSER_CDP") {
            self.cdp_url = Some(v);
        }
        if let Some(v) = nz("DEV_TEAM_CHROME") {
            self.chrome = Some(PathBuf::from(v));
        }
        if let Some(v) = nz("DEV_TEAM_BROWSER_HEADED") {
            self.headless = !truthy(&v);
        }
        if let Some(v) = nz("DEV_TEAM_BROWSER_LOCAL_ORIGINS") {
            self.local_origins = v
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect();
        }
        if let Some(p) = nz("DEV_TEAM_GATEWAY_PORT").and_then(|v| v.parse::<u16>().ok()) {
            self.refuse_ports.push(p);
        }
    }

    pub fn origins(&self) -> LocalOrigins {
        LocalOrigins::new(self.local_origins.clone(), self.refuse_ports.clone())
    }
}

pub fn browser_dir() -> PathBuf {
    crate::paths::home().join("browser")
}
pub fn screenshot_dir() -> PathBuf {
    browser_dir().join("screenshots")
}
pub fn profile_dir() -> PathBuf {
    browser_dir().join("profile")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_and_env() {
        let mut s = Settings::from_toml(
            "[browser]\nenabled = true\ncdp_url = \"http://127.0.0.1:9222\"\nheadless = false\nlocal_origins = [\"localhost:5173\"]\nmax_tabs = 3\nmax_ops = 5\nresolve_dns = false\n",
        );
        assert_eq!(s.enabled, Some(true));
        assert!(!s.headless && !s.resolve_dns);
        assert_eq!((s.max_tabs, s.max_ops), (3, 5));
        assert!(s.origins().entries_len() == 1);
        s.apply_env(|k| match k {
            "DEV_TEAM_BROWSER" => Some("0".into()),
            "DEV_TEAM_GATEWAY_PORT" => Some("9000".into()),
            "DEV_TEAM_BROWSER_LOCAL_ORIGINS" => Some("localhost:1, 127.0.0.1:2".into()),
            _ => None,
        });
        assert_eq!(s.enabled, Some(false));
        assert!(s.refuse_ports.contains(&9000) && s.refuse_ports.contains(&DEFAULT_GATEWAY_PORT));
        assert_eq!(s.local_origins.len(), 2);
        // Garbage config falls back to defaults.
        assert_eq!(Settings::from_toml("not = [toml").max_tabs, 8);
    }
}
