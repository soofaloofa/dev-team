//! Static dashboard assets (`/ui/{file}`): the shell page loads these ES modules and the
//! stylesheet. Embedded at build time; no build step.

macro_rules! asset {
    ($n:literal, $t:literal) => {
        ($n, $t, include_str!(concat!("ui/", $n)))
    };
}

pub const FILES: &[(&str, &str, &str)] = &[
    asset!("style.css", "text/css; charset=utf-8"),
    asset!("core.js", "text/javascript; charset=utf-8"),
    asset!("app.js", "text/javascript; charset=utf-8"),
    asset!("chat.js", "text/javascript; charset=utf-8"),
    asset!("crews.js", "text/javascript; charset=utf-8"),
    asset!("channels.js", "text/javascript; charset=utf-8"),
    asset!("work.js", "text/javascript; charset=utf-8"),
    asset!("schedule.js", "text/javascript; charset=utf-8"),
    asset!("memory.js", "text/javascript; charset=utf-8"),
    asset!("knowledge.js", "text/javascript; charset=utf-8"),
    asset!("activity.js", "text/javascript; charset=utf-8"),
    asset!("settings.js", "text/javascript; charset=utf-8"),
];

pub fn lookup(name: &str) -> Option<(&'static str, std::borrow::Cow<'static, str>)> {
    let (_, t, b) = FILES.iter().find(|(n, _, _)| *n == name)?;
    // Debug builds can serve the files straight from disk (`DEV_TEAM_UI_DIR=src/httpgw/ui`) so a
    // UI edit needs a reload, not a rebuild.
    if cfg!(debug_assertions) {
        if let Some(dir) = std::env::var_os("DEV_TEAM_UI_DIR") {
            if let Ok(s) = std::fs::read_to_string(std::path::Path::new(&dir).join(name)) {
                return Some((t, s.into()));
            }
        }
    }
    Some((t, (*b).into()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_asset_is_non_empty_and_known() {
        for (n, _, b) in super::FILES {
            assert!(!b.trim().is_empty(), "{n} is empty");
        }
        assert!(super::lookup("core.js").is_some());
        assert!(super::lookup("../mod.rs").is_none());
    }
}
