//! Computer use: screenshot / mouse / keyboard tools for the operator's own desktop.
//!
//! macOS drives `screencapture` + `cliclick` + `osascript`; Linux (X11) drives a screenshot tool
//! (`scrot`/`maim`/`import`/`grim`) + `xdotool`. Everything is OFF until the operator opts in
//! out-of-band: `~/.dev-team/computer_use.json` with `{"enabled": true}`. The dev-team home is a
//! protected sensitive path in the gate, so the agent cannot write that file itself. Each call
//! re-reads the file (fail closed), every tool asks for approval in `ask` mode, and none of them
//! exist in `readonly` mode.
//!
//! Screenshots come back as image results. Tool output is a plain string everywhere in the crate,
//! so images ride in-band as a marker (`\u{1f}IMG:<fmt>:<base64>\u{1f}`) that the Bedrock backend
//! turns into a Converse `image` content block ([`split_images`]); every human-facing surface
//! uses [`strip_images`]. Coordinates the model sends are in screenshot pixels; the last
//! screenshot's scale maps them onto logical screen points (Retina).
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ------------------------------------------------------------------ image markers

const MARK: char = '\u{1f}';
/// Longest edge of a returned screenshot.
pub const MAX_EDGE: u32 = 1568;
/// Cap on a returned image (Bedrock limit is 3.75 MB).
pub const MAX_IMAGE_BYTES: usize = 3_500_000;

/// In-band image marker for tool output.
pub fn encode_image(format: &str, bytes: &[u8]) -> String {
    format!(
        "{MARK}IMG:{format}:{}{MARK}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// Split tool output into its text and `(format, base64)` images (in order).
pub fn split_images(s: &str) -> (String, Vec<(String, String)>) {
    if !s.contains(MARK) {
        return (s.to_string(), Vec::new());
    }
    let mut text = String::new();
    let mut imgs = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find(MARK) {
        text.push_str(&rest[..i]);
        let after = &rest[i + MARK.len_utf8()..];
        match after.find(MARK) {
            Some(j) => {
                let body = &after[..j];
                match body.strip_prefix("IMG:").and_then(|b| b.split_once(':')) {
                    Some((f, d)) if !f.is_empty() && !d.is_empty() => {
                        imgs.push((f.to_string(), d.to_string()))
                    }
                    _ => {}
                }
                rest = &after[j + MARK.len_utf8()..];
            }
            None => {
                // Unterminated marker: keep the remaining text, never the marker itself.
                text.push_str(after);
                rest = "";
            }
        }
    }
    text.push_str(rest);
    (text, imgs)
}

/// Remove every image-marker delimiter from untrusted text so it cannot forge an image block.
pub fn strip_marks(s: &str) -> String {
    s.chars().filter(|c| *c != MARK).collect()
}

/// True for tools whose output legitimately carries image markers.
pub fn emits_images(tool: &str) -> bool {
    // MCP tools qualify: `mcp_client::render_result` strips forged markers and only adds
    // validated image parts.
    matches!(tool, "browser" | "computer_screenshot" | "read_file") || tool.starts_with("mcp__")
}

/// Text with every image replaced by a short placeholder (for events, logs, summaries).
pub fn strip_images(s: &str) -> String {
    if !s.contains(MARK) {
        return s.to_string();
    }
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(MARK) {
        out.push_str(&rest[..i]);
        let after = &rest[i + MARK.len_utf8()..];
        match after.find(MARK) {
            Some(j) => {
                let body = &after[..j];
                let fmt = body.split(':').nth(1).unwrap_or("?");
                out.push_str(&format!("[image: {fmt}, {} KB]", body.len() * 3 / 4 / 1024));
                rest = &after[j + MARK.len_utf8()..];
            }
            None => {
                out.push_str(after);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Keep only the newest `keep` images across the history; older ones become a short note so a
/// long GUI session does not resend every screenshot each turn. None when nothing changes.
pub fn prune_old_images(
    msgs: &[crate::types::Message],
    keep: usize,
) -> Option<Vec<crate::types::Message>> {
    use crate::types::Block;
    let count = |c: &str| {
        if c.contains(MARK) {
            split_images(c).1.len()
        } else {
            0
        }
    };
    let total: usize = msgs
        .iter()
        .flat_map(|m| m.content.iter())
        .map(|b| match b {
            Block::ToolResult { content, .. } => count(content),
            _ => 0,
        })
        .sum();
    if total <= keep {
        return None;
    }
    let mut drop = total - keep;
    let mut out = msgs.to_vec();
    for m in out.iter_mut() {
        for b in m.content.iter_mut() {
            if let Block::ToolResult { content, .. } = b {
                let n = count(content);
                if n == 0 || drop == 0 {
                    continue;
                }
                let (text, imgs) = split_images(content);
                let omit = n.min(drop);
                drop -= omit;
                let mut c = text;
                for (f, d) in imgs.into_iter().skip(omit) {
                    c.push_str(&format!("\n{MARK}IMG:{f}:{d}{MARK}"));
                }
                if omit > 0 {
                    c.push_str("\n[earlier screenshot omitted]");
                }
                *content = c;
            }
        }
    }
    Some(out)
}

/// Length of the text part only (images do not count toward compaction thresholds).
pub fn text_len(s: &str) -> usize {
    if s.contains(MARK) {
        strip_images(s).len()
    } else {
        s.len()
    }
}

// ------------------------------------------------------------------ opt-in state

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Opt {
    pub enabled: bool,
    /// Observation only: screenshots allowed, mouse and keyboard refused.
    pub screenshot_only: bool,
}

pub fn state_file() -> PathBuf {
    crate::paths::home().join("computer_use.json")
}

/// Read the keystone. Missing, unreadable, symlinked, or malformed all read as disabled.
pub fn load_opt(path: &Path) -> Opt {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Opt::default();
    };
    if !meta.is_file() {
        return Opt::default();
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Opt::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return Opt::default();
    };
    Opt {
        enabled: v.get("enabled").and_then(|x| x.as_bool()) == Some(true),
        screenshot_only: v.get("screenshot_only").and_then(|x| x.as_bool()) == Some(true),
    }
}

// ------------------------------------------------------------------ platform plans

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Linux,
}

impl Platform {
    pub fn detect() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::Mac)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub prog: String,
    pub args: Vec<String>,
}

fn cmd(prog: &str, args: &[&str]) -> Cmd {
    Cmd {
        prog: prog.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Move,
    Click,
    DoubleClick,
    RightClick,
    Drag,
    Scroll,
}

impl MouseAction {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "move" => Self::Move,
            "click" | "left_click" => Self::Click,
            "double_click" => Self::DoubleClick,
            "right_click" => Self::RightClick,
            "drag" => Self::Drag,
            "scroll" => Self::Scroll,
            o => bail!(
                "unknown mouse action `{o}` (move|click|double_click|right_click|drag|scroll)"
            ),
        })
    }
}

/// Commands for a mouse action in logical screen points.
pub fn mouse_plan(
    p: Platform,
    a: MouseAction,
    at: Option<(i64, i64)>,
    to: Option<(i64, i64)>,
    scroll: (i64, i64),
) -> Result<Vec<Cmd>> {
    let need = |o: Option<(i64, i64)>, what: &str| o.ok_or_else(|| anyhow!("{what} is required"));
    match (p, a) {
        (Platform::Mac, MouseAction::Scroll) => bail!(
            "scroll is not supported on macOS (cliclick has no wheel); use computer_keyboard with pagedown/pageup or the arrow keys"
        ),
        (Platform::Mac, a) => {
            let (x, y) = need(at, "x and y")?;
            let a1 = match a {
                MouseAction::Move => format!("m:{x},{y}"),
                MouseAction::Click => format!("c:{x},{y}"),
                MouseAction::DoubleClick => format!("dc:{x},{y}"),
                MouseAction::RightClick => format!("rc:{x},{y}"),
                MouseAction::Drag => {
                    let (x2, y2) = need(to, "x2 and y2")?;
                    return Ok(vec![Cmd {
                        prog: "cliclick".into(),
                        args: vec![
                            format!("dd:{x},{y}"),
                            format!("m:{x2},{y2}"),
                            format!("du:{x2},{y2}"),
                        ],
                    }]);
                }
                MouseAction::Scroll => unreachable!(),
            };
            Ok(vec![Cmd {
                prog: "cliclick".into(),
                args: vec![a1],
            }])
        }
        (Platform::Linux, a) => {
            let mv = |(x, y): (i64, i64)| cmd("xdotool", &["mousemove", &x.to_string(), &y.to_string()]);
            match a {
                MouseAction::Move => Ok(vec![mv(need(at, "x and y")?)]),
                MouseAction::Click => Ok(vec![mv(need(at, "x and y")?), cmd("xdotool", &["click", "1"])]),
                MouseAction::DoubleClick => Ok(vec![
                    mv(need(at, "x and y")?),
                    cmd("xdotool", &["click", "--repeat", "2", "--delay", "60", "1"]),
                ]),
                MouseAction::RightClick => Ok(vec![mv(need(at, "x and y")?), cmd("xdotool", &["click", "3"])]),
                MouseAction::Drag => {
                    let from = need(at, "x and y")?;
                    let (x2, y2) = need(to, "x2 and y2")?;
                    Ok(vec![
                        mv(from),
                        cmd("xdotool", &["mousedown", "1"]),
                        mv((x2, y2)),
                        cmd("xdotool", &["mouseup", "1"]),
                    ])
                }
                MouseAction::Scroll => {
                    let (dx, dy) = scroll;
                    if dx == 0 && dy == 0 {
                        bail!("scroll needs a non-zero dx or dy");
                    }
                    let mut v = Vec::new();
                    if let Some(p) = at {
                        v.push(mv(p));
                    }
                    if dy != 0 {
                        let b = if dy > 0 { "5" } else { "4" };
                        v.push(cmd("xdotool", &["click", "--repeat", &dy.abs().min(50).to_string(), b]));
                    }
                    if dx != 0 {
                        let b = if dx > 0 { "7" } else { "6" };
                        v.push(cmd("xdotool", &["click", "--repeat", &dx.abs().min(50).to_string(), b]));
                    }
                    Ok(v)
                }
            }
        }
    }
}

/// Parse `cmd+shift+s` into (modifiers, key). Modifiers canonicalize to
/// `command|control|option|shift`.
pub fn parse_chord(s: &str) -> Result<(Vec<&'static str>, String)> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
        bail!("invalid key `{s}`");
    }
    let (key, mods) = parts.split_last().expect("non-empty");
    let mut out = Vec::new();
    for m in mods {
        let c = match m.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "super" | "meta" | "win" => "command",
            "ctrl" | "control" => "control",
            "alt" | "option" | "opt" => "option",
            "shift" => "shift",
            o => bail!("unknown modifier `{o}`"),
        };
        if !out.contains(&c) {
            out.push(c);
        }
    }
    let k = key.to_string();
    let named = named_key(&k.to_ascii_lowercase()).is_some();
    let single = k.chars().count() == 1 && k.chars().all(|c| c.is_ascii_graphic());
    let fkey = k.is_ascii()
        && (2..=3).contains(&k.len())
        && k[..1].eq_ignore_ascii_case("f")
        && k[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n));
    if !(named || single || fkey) {
        bail!("unknown key `{k}`");
    }
    Ok((out, k))
}

/// (mac key code, xdotool keysym) for a named key.
fn named_key(k: &str) -> Option<(u8, &'static str)> {
    Some(match k {
        "return" | "enter" => (36, "Return"),
        "tab" => (48, "Tab"),
        "space" => (49, "space"),
        "escape" | "esc" => (53, "Escape"),
        "backspace" => (51, "BackSpace"),
        // Mac "delete" is the backspace key; elsewhere it is forward delete.
        "delete" => (51, "Delete"),
        "forwarddelete" => (117, "Delete"),
        "up" => (126, "Up"),
        "down" => (125, "Down"),
        "left" => (123, "Left"),
        "right" => (124, "Right"),
        "home" => (115, "Home"),
        "end" => (119, "End"),
        "pageup" => (116, "Prior"),
        "pagedown" => (121, "Next"),
        _ => return None,
    })
}

fn mac_fkey(n: u8) -> u8 {
    [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111][(n - 1) as usize]
}

fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn key_plan(p: Platform, chord: &str) -> Result<Vec<Cmd>> {
    let (mods, key) = parse_chord(chord)?;
    match p {
        Platform::Mac => {
            let lk = key.to_ascii_lowercase();
            let using = if mods.is_empty() {
                String::new()
            } else {
                format!(
                    " using {{{}}}",
                    mods.iter()
                        .map(|m| format!("{m} down"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let action = if let Some((code, _)) = named_key(&lk) {
                format!("key code {code}{using}")
            } else if lk.len() >= 2 && lk.starts_with('f') {
                let n: u8 = lk[1..].parse().expect("validated");
                format!("key code {}{using}", mac_fkey(n))
            } else {
                format!("keystroke \"{}\"{using}", applescript_escape(&key))
            };
            Ok(vec![cmd(
                "osascript",
                &[
                    "-e",
                    &format!("tell application \"System Events\" to {action}"),
                ],
            )])
        }
        Platform::Linux => {
            let lk = key.to_ascii_lowercase();
            let ksym = if let Some((_, s)) = named_key(&lk) {
                s.to_string()
            } else if lk.len() >= 2 && lk.starts_with('f') {
                format!("F{}", &lk[1..])
            } else {
                key.clone()
            };
            let mut parts: Vec<String> = mods
                .iter()
                .map(|m| match *m {
                    "command" => "super",
                    "control" => "ctrl",
                    "option" => "alt",
                    o => o,
                })
                .map(String::from)
                .collect();
            parts.push(ksym);
            Ok(vec![cmd("xdotool", &["key", "--", &parts.join("+")])])
        }
    }
}

pub const MAX_TYPE_CHARS: usize = 4000;

pub fn type_plan(p: Platform, text: &str) -> Result<Vec<Cmd>> {
    if text.is_empty() {
        bail!("`text` is required");
    }
    if text.chars().count() > MAX_TYPE_CHARS {
        bail!("text too long (max {MAX_TYPE_CHARS} chars)");
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        bail!("text contains control characters; use the key action for special keys");
    }
    match p {
        Platform::Mac => {
            let mut script = vec!["tell application \"System Events\"".to_string()];
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    script.push("key code 36".into());
                }
                if !line.is_empty() {
                    script.push(format!("keystroke \"{}\"", applescript_escape(line)));
                }
            }
            script.push("end tell".into());
            let mut args = Vec::new();
            for l in script {
                args.push("-e".to_string());
                args.push(l);
            }
            Ok(vec![Cmd {
                prog: "osascript".into(),
                args,
            }])
        }
        Platform::Linux => Ok(vec![cmd("xdotool", &["type", "--delay", "12", "--", text])]),
    }
}

/// Candidate screenshot commands in preference order; the first whose binary exists wins.
pub fn screenshot_cmds(p: Platform, path: &str) -> Vec<Cmd> {
    match p {
        Platform::Mac => vec![cmd("screencapture", &["-x", "-t", "png", path])],
        Platform::Linux => vec![
            cmd("scrot", &["-o", "-z", path]),
            cmd("maim", &[path]),
            cmd("grim", &[path]),
            cmd("import", &["-window", "root", path]),
        ],
    }
}

fn resize_cmd(p: Platform, path: &str) -> Cmd {
    let e = MAX_EDGE.to_string();
    match p {
        Platform::Mac => cmd("sips", &["-Z", &e, path]),
        Platform::Linux => cmd("convert", &[path, "-resize", &format!("{e}x{e}>"), path]),
    }
}

fn screen_size_cmd(p: Platform) -> Cmd {
    match p {
        Platform::Mac => cmd(
            "osascript",
            &[
                "-e",
                "tell application \"Finder\" to get bounds of window of desktop",
            ],
        ),
        Platform::Linux => cmd("xdotool", &["getdisplaygeometry"]),
    }
}

/// Logical screen size from `screen_size_cmd` output ("0, 0, 1512, 982" or "1920 1080").
pub fn parse_screen_size(p: Platform, out: &str) -> Option<(u32, u32)> {
    let nums: Vec<i64> = out
        .split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    let (w, h) = match (p, nums.as_slice()) {
        (Platform::Mac, [x0, y0, x1, y1]) => (x1 - x0, y1 - y0),
        (Platform::Linux, [w, h]) => (*w, *h),
        _ => return None,
    };
    (w > 0 && h > 0).then_some((w as u32, h as u32))
}

pub fn png_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 24 || &b[..8] != b"\x89PNG\r\n\x1a\n" || &b[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(b[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(b[20..24].try_into().ok()?);
    Some((w, h))
}

// ------------------------------------------------------------------ runner

#[async_trait]
pub trait Runner: Send + Sync {
    /// Run a program; Ok(stdout) on exit 0, Err otherwise (including "not installed").
    async fn run(&self, c: &Cmd) -> Result<String>;
}

pub struct SysRunner;

#[async_trait]
impl Runner for SysRunner {
    async fn run(&self, c: &Cmd) -> Result<String> {
        let child = tokio::process::Command::new(&c.prog)
            .args(&c.args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = match tokio::time::timeout(Duration::from_secs(20), child).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("`{}` is not installed", c.prog)
            }
            Ok(Err(e)) => bail!("`{}` failed to start: {e}", c.prog),
            Err(_) => bail!("`{}` timed out", c.prog),
        };
        if !out.status.success() {
            let e = String::from_utf8_lossy(&out.stderr);
            bail!(
                "`{}` failed: {}",
                c.prog,
                e.trim().chars().take(300).collect::<String>()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

// ------------------------------------------------------------------ tools

struct State {
    platform: Platform,
    runner: Arc<dyn Runner>,
    opt_file: PathBuf,
    tmp_dir: PathBuf,
    /// screenshot-pixel -> logical-point scale from the last screenshot.
    scale: Mutex<(f64, f64)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Screenshot,
    Mouse,
    Keyboard,
}

pub struct ComputerTool {
    kind: Kind,
    st: Arc<State>,
}

/// The computer-use tools, or nothing when the platform is unsupported or the operator has not
/// opted in. The per-call check still applies if the file flips off mid-session.
pub fn tools() -> Vec<Arc<dyn ExtraTool>> {
    let Some(p) = Platform::detect() else {
        return Vec::new();
    };
    tools_with(p, Arc::new(SysRunner), state_file(), std::env::temp_dir())
}

pub fn tools_with(
    platform: Platform,
    runner: Arc<dyn Runner>,
    opt_file: PathBuf,
    tmp_dir: PathBuf,
) -> Vec<Arc<dyn ExtraTool>> {
    if !load_opt(&opt_file).enabled {
        return Vec::new();
    }
    let st = Arc::new(State {
        platform,
        runner,
        opt_file,
        tmp_dir,
        scale: Mutex::new((1.0, 1.0)),
    });
    [Kind::Screenshot, Kind::Mouse, Kind::Keyboard]
        .into_iter()
        .map(|kind| {
            Arc::new(ComputerTool {
                kind,
                st: st.clone(),
            }) as Arc<dyn ExtraTool>
        })
        .collect()
}

fn int(v: &Value, k: &str) -> Result<Option<i64>> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => {
            let n = x
                .as_i64()
                .or_else(|| {
                    x.as_f64()
                        .filter(|f| f.is_finite())
                        .map(|f| f.round() as i64)
                })
                .ok_or_else(|| anyhow!("`{k}` must be a number"))?;
            Ok(Some(n))
        }
    }
}

fn pt(v: &Value, xk: &str, yk: &str) -> Result<Option<(i64, i64)>> {
    match (int(v, xk)?, int(v, yk)?) {
        (Some(x), Some(y)) => {
            if !(0..=30_000).contains(&x) || !(0..=30_000).contains(&y) {
                bail!("coordinates out of range");
            }
            Ok(Some((x, y)))
        }
        (None, None) => Ok(None),
        _ => bail!("`{xk}` and `{yk}` must be given together"),
    }
}

impl State {
    fn to_screen(&self, p: (i64, i64)) -> (i64, i64) {
        let (sx, sy) = *self.scale.lock().unwrap_or_else(|e| e.into_inner());
        (
            (p.0 as f64 * sx).round() as i64,
            (p.1 as f64 * sy).round() as i64,
        )
    }

    async fn run_all(&self, cmds: &[Cmd]) -> Result<()> {
        for c in cmds {
            self.runner.run(c).await?;
        }
        Ok(())
    }

    async fn screenshot(&self) -> Result<ToolOutput> {
        let path = self
            .tmp_dir
            .join(format!("dt-screen-{}.png", uuid::Uuid::new_v4().simple()));
        let ps = path.to_string_lossy().to_string();
        let r = self.capture(&ps).await;
        let _ = std::fs::remove_file(&path);
        let (bytes, shown, logical) = r?;
        if let Some((lw, lh)) = logical {
            *self.scale.lock().unwrap_or_else(|e| e.into_inner()) =
                (lw as f64 / shown.0 as f64, lh as f64 / shown.1 as f64);
        } else {
            *self.scale.lock().unwrap_or_else(|e| e.into_inner()) = (1.0, 1.0);
        }
        Ok(ToolOutput::ok(format!(
            "Screenshot {}x{} px. Coordinates for computer_mouse are in this image's pixels.\n{}",
            shown.0,
            shown.1,
            encode_image("png", &bytes)
        )))
    }

    #[allow(clippy::type_complexity)]
    async fn capture(&self, ps: &str) -> Result<(Vec<u8>, (u32, u32), Option<(u32, u32)>)> {
        let mut last = anyhow!("no screenshot tool available");
        let mut ok = false;
        for c in screenshot_cmds(self.platform, ps) {
            match self.runner.run(&c).await {
                Ok(_) => {
                    ok = true;
                    break;
                }
                Err(e) => last = e,
            }
        }
        if !ok {
            return Err(last);
        }
        // Best effort: downscale; a missing resizer just means a bigger image.
        let _ = self.runner.run(&resize_cmd(self.platform, ps)).await;
        let bytes = std::fs::read(ps).map_err(|e| anyhow!("screenshot file missing: {e}"))?;
        if bytes.len() > MAX_IMAGE_BYTES {
            bail!(
                "screenshot is {} KB, over the {} KB limit (install ImageMagick or sips to downscale)",
                bytes.len() / 1024,
                MAX_IMAGE_BYTES / 1024
            );
        }
        let shown = png_dims(&bytes).ok_or_else(|| anyhow!("screenshot is not a PNG"))?;
        let logical = match self.runner.run(&screen_size_cmd(self.platform)).await {
            Ok(o) => parse_screen_size(self.platform, &o),
            Err(_) => None,
        };
        Ok((bytes, shown, logical))
    }

    async fn mouse(&self, input: &Value) -> Result<String> {
        let action =
            MouseAction::parse(input.get("action").and_then(|v| v.as_str()).unwrap_or(""))?;
        let at = pt(input, "x", "y")?.map(|p| self.to_screen(p));
        let to = pt(input, "x2", "y2")?.map(|p| self.to_screen(p));
        let sc = (
            int(input, "dx")?.unwrap_or(0).clamp(-1000, 1000),
            int(input, "dy")?.unwrap_or(0).clamp(-1000, 1000),
        );
        let plan = mouse_plan(self.platform, action, at, to, sc)?;
        self.run_all(&plan).await?;
        Ok(match (action, at) {
            (MouseAction::Scroll, _) => format!("ok: scrolled dx={} dy={}", sc.0, sc.1),
            (a, Some((x, y))) => format!("ok: {a:?} at screen point ({x}, {y})"),
            _ => "ok".into(),
        })
    }

    async fn keyboard(&self, input: &Value) -> Result<String> {
        let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("");
        match action {
            "type" => {
                let t = input.get("text").and_then(|v| v.as_str()).unwrap_or("");
                self.run_all(&type_plan(self.platform, t)?).await?;
                Ok(format!("ok: typed {} chars", t.chars().count()))
            }
            "key" => {
                let k = input.get("key").and_then(|v| v.as_str()).unwrap_or("");
                self.run_all(&key_plan(self.platform, k)?).await?;
                Ok(format!("ok: pressed {k}"))
            }
            o => bail!("unknown keyboard action `{o}` (type|key)"),
        }
    }
}

#[async_trait]
impl ExtraTool for ComputerTool {
    fn spec(&self) -> ToolSpec {
        match self.kind {
            Kind::Screenshot => ToolSpec {
                name: "computer_screenshot".into(),
                description: "Capture the operator's whole screen and return it as an image. Mouse coordinates for computer_mouse are in the pixels of the most recent screenshot, so take one first.".into(),
                input_schema: json!({"type":"object","properties":{}}),
            },
            Kind::Mouse => ToolSpec {
                name: "computer_mouse".into(),
                description: "Move or click the real mouse pointer, drag, or scroll (Linux only). x/y are pixels in the last screenshot; drag also takes x2/y2 (end point); scroll takes dx/dy wheel clicks (positive dy scrolls down).".into(),
                input_schema: json!({"type":"object","properties":{
                    "action":{"type":"string","enum":["move","click","double_click","right_click","drag","scroll"]},
                    "x":{"type":"integer"},"y":{"type":"integer"},
                    "x2":{"type":"integer"},"y2":{"type":"integer"},
                    "dx":{"type":"integer"},"dy":{"type":"integer"}
                },"required":["action"]}),
            },
            Kind::Keyboard => ToolSpec {
                name: "computer_keyboard".into(),
                description: "Send keyboard input to the focused app. action=type with `text`, or action=key with `key` such as `Return`, `Escape`, `cmd+s`, `ctrl+shift+t`, `pagedown`, `f5`.".into(),
                input_schema: json!({"type":"object","properties":{
                    "action":{"type":"string","enum":["type","key"]},
                    "text":{"type":"string"},
                    "key":{"type":"string"}
                },"required":["action"]}),
            },
        }
    }

    fn requires_approval(&self) -> bool {
        true
    }

    async fn call(&self, input: Value) -> ToolOutput {
        let opt = load_opt(&self.st.opt_file);
        if !opt.enabled {
            return ToolOutput::err(
                "computer use is disabled; the operator must enable it in computer_use.json",
            );
        }
        if opt.screenshot_only && self.kind != Kind::Screenshot {
            return ToolOutput::err("computer use is in screenshot-only mode");
        }
        let r = match self.kind {
            Kind::Screenshot => self.st.screenshot().await,
            Kind::Mouse => self.st.mouse(&input).await.map(ToolOutput::ok),
            Kind::Keyboard => self.st.keyboard(&input).await.map(ToolOutput::ok),
        };
        r.unwrap_or_else(|e| ToolOutput::err(format!("computer use failed: {e}")))
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b.extend([8, 6, 0, 0, 0]);
        b
    }

    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<Cmd>>,
        missing: Vec<&'static str>,
        size_out: String,
        shot: Vec<u8>,
    }

    #[async_trait]
    impl Runner for Fake {
        async fn run(&self, c: &Cmd) -> Result<String> {
            self.log.lock().unwrap().push(c.clone());
            if self.missing.contains(&c.prog.as_str()) {
                bail!("`{}` is not installed", c.prog);
            }
            if matches!(
                c.prog.as_str(),
                "screencapture" | "scrot" | "maim" | "grim" | "import"
            ) {
                std::fs::write(c.args.last().unwrap(), &self.shot).unwrap();
            }
            if c.args
                .iter()
                .any(|a| a == "getdisplaygeometry" || a.contains("bounds of window"))
            {
                return Ok(self.size_out.clone());
            }
            Ok(String::new())
        }
    }

    fn enabled_file(d: &Path, body: &str) -> PathBuf {
        let p = d.join("computer_use.json");
        std::fs::write(&p, body).unwrap();
        p
    }

    fn mk(
        p: Platform,
        fake: Arc<Fake>,
        body: &str,
    ) -> (Vec<Arc<dyn ExtraTool>>, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        let f = enabled_file(d.path(), body);
        let t = tools_with(p, fake, f, d.path().to_path_buf());
        (t, d)
    }

    fn by<'a>(t: &'a [Arc<dyn ExtraTool>], n: &str) -> &'a Arc<dyn ExtraTool> {
        t.iter().find(|x| x.spec().name == n).unwrap()
    }

    #[test]
    fn non_ascii_keys_error_instead_of_panicking() {
        for k in ["é", "€", "日", "cmd+é"] {
            assert!(parse_chord(k).is_err(), "{k}");
        }
        assert!(parse_chord("f5").is_ok());
    }

    #[test]
    fn image_markers_roundtrip() {
        let s = format!("hello {} tail", encode_image("png", b"abc"));
        let (t, i) = split_images(&s);
        assert_eq!(t, "hello  tail");
        assert_eq!(i, vec![("png".to_string(), "YWJj".to_string())]);
        assert!(strip_images(&s).contains("[image: png"));
        assert_eq!(text_len(&s), strip_images(&s).len());
        let (t, i) = split_images("plain");
        assert_eq!((t.as_str(), i.len()), ("plain", 0));
        // unterminated marker keeps the text, never an image
        let (t, i) = split_images("a\u{1f}IMG:png:xx and more");
        assert_eq!((t.as_str(), i.len()), ("aIMG:png:xx and more", 0));
        assert_eq!(strip_marks("a\u{1f}b"), "ab");
    }

    #[test]
    fn prune_keeps_newest_images() {
        use crate::types::{Block, Message, Role};
        let tr = |i: u8| Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: i.to_string(),
                content: format!("shot {i}\n{}", encode_image("png", &[i])),
                is_error: false,
            }],
        };
        let h = vec![tr(1), tr(2), tr(3)];
        assert!(prune_old_images(&h, 3).is_none());
        let p = prune_old_images(&h, 2).unwrap();
        let get = |m: &Message| match &m.content[0] {
            Block::ToolResult { content, .. } => content.clone(),
            _ => unreachable!(),
        };
        assert!(get(&p[0]).contains("omitted") && split_images(&get(&p[0])).1.is_empty());
        assert_eq!(split_images(&get(&p[1])).1.len(), 1);
        assert_eq!(split_images(&get(&p[2])).1.len(), 1);
    }

    #[test]
    fn bedrock_gets_image_content_block() {
        use crate::types::Block;
        let b = Block::ToolResult {
            tool_use_id: "t".into(),
            content: format!("shot\n{}", encode_image("png", b"abc")),
            is_error: false,
        };
        let v = crate::backend::bedrock::block_to_json(&b).unwrap();
        let c = &v["toolResult"]["content"];
        assert_eq!(c[0]["text"], "shot\n");
        assert_eq!(c[1]["image"]["format"], "png");
        assert_eq!(c[1]["image"]["source"]["bytes"], "YWJj");
    }

    #[test]
    fn keystone_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.json");
        assert!(!load_opt(&p).enabled);
        std::fs::write(&p, "{not json").unwrap();
        assert!(!load_opt(&p).enabled);
        std::fs::write(&p, r#"{"enabled":"yes"}"#).unwrap();
        assert!(!load_opt(&p).enabled);
        std::fs::write(&p, r#"{"enabled":true,"screenshot_only":true}"#).unwrap();
        assert_eq!(
            load_opt(&p),
            Opt {
                enabled: true,
                screenshot_only: true
            }
        );
        #[cfg(unix)]
        {
            let l = d.path().join("link.json");
            std::os::unix::fs::symlink(&p, &l).unwrap();
            assert!(!load_opt(&l).enabled);
        }
    }

    #[test]
    fn no_tools_unless_enabled() {
        let (t, _d) = mk(
            Platform::Linux,
            Arc::new(Fake::default()),
            r#"{"enabled":false}"#,
        );
        assert!(t.is_empty());
        let (t, _d) = mk(
            Platform::Linux,
            Arc::new(Fake::default()),
            r#"{"enabled":true}"#,
        );
        assert_eq!(t.len(), 3);
        assert!(t.iter().all(|x| x.requires_approval() && !x.read_only()));
    }

    #[tokio::test]
    async fn flipping_off_mid_session_refuses() {
        let d = tempfile::tempdir().unwrap();
        let f = enabled_file(d.path(), r#"{"enabled":true}"#);
        let t = tools_with(
            Platform::Linux,
            Arc::new(Fake::default()),
            f.clone(),
            d.path().into(),
        );
        std::fs::write(&f, r#"{"enabled":false}"#).unwrap();
        let o = by(&t, "computer_mouse")
            .call(json!({"action":"move","x":1,"y":1}))
            .await;
        assert!(o.is_error && o.content.contains("disabled"));
    }

    #[tokio::test]
    async fn screenshot_only_blocks_input() {
        let fake = Arc::new(Fake {
            shot: png(10, 10),
            ..Default::default()
        });
        let (t, _d) = mk(
            Platform::Linux,
            fake.clone(),
            r#"{"enabled":true,"screenshot_only":true}"#,
        );
        let o = by(&t, "computer_keyboard")
            .call(json!({"action":"type","text":"x"}))
            .await;
        assert!(o.is_error);
        assert!(fake.log.lock().unwrap().is_empty());
        let o = by(&t, "computer_screenshot").call(json!({})).await;
        assert!(!o.is_error);
    }

    #[tokio::test]
    async fn screenshot_returns_image_and_sets_scale() {
        let fake = Arc::new(Fake {
            shot: png(2000, 1000),
            size_out: "0, 0, 1000, 500".into(),
            ..Default::default()
        });
        let (t, d) = mk(Platform::Mac, fake.clone(), r#"{"enabled":true}"#);
        let o = by(&t, "computer_screenshot").call(json!({})).await;
        assert!(!o.is_error, "{}", o.content);
        let (txt, imgs) = split_images(&o.content);
        assert!(txt.contains("2000x1000"));
        assert_eq!(imgs.len(), 1);
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&imgs[0].1)
            .unwrap();
        assert_eq!(png_dims(&raw), Some((2000, 1000)));
        // temp file cleaned up
        assert!(std::fs::read_dir(d.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("dt-screen")));
        // click at image pixel (1000, 500) -> logical (500, 250)
        let o = by(&t, "computer_mouse")
            .call(json!({"action":"click","x":1000,"y":500}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        let log = fake.log.lock().unwrap();
        let last = log.last().unwrap();
        assert_eq!(
            (last.prog.as_str(), last.args[0].as_str()),
            ("cliclick", "c:500,250")
        );
        assert!(log.iter().any(|c| c.prog == "sips"));
    }

    #[tokio::test]
    async fn linux_screenshot_falls_back_across_tools() {
        let fake = Arc::new(Fake {
            shot: png(800, 600),
            size_out: "800 600".into(),
            missing: vec!["scrot", "maim"],
            ..Default::default()
        });
        let (t, _d) = mk(Platform::Linux, fake.clone(), r#"{"enabled":true}"#);
        let o = by(&t, "computer_screenshot").call(json!({})).await;
        assert!(!o.is_error, "{}", o.content);
        let progs: Vec<String> = fake
            .log
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.prog.clone())
            .collect();
        assert_eq!(&progs[..3], ["scrot", "maim", "grim"]);
    }

    #[tokio::test]
    async fn screenshot_failure_is_an_error() {
        let fake = Arc::new(Fake {
            missing: vec!["scrot", "maim", "grim", "import"],
            ..Default::default()
        });
        let (t, _d) = mk(Platform::Linux, fake, r#"{"enabled":true}"#);
        let o = by(&t, "computer_screenshot").call(json!({})).await;
        assert!(o.is_error && o.content.contains("not installed"));
    }

    #[test]
    fn linux_mouse_plans() {
        let p = mouse_plan(
            Platform::Linux,
            MouseAction::Drag,
            Some((1, 2)),
            Some((3, 4)),
            (0, 0),
        )
        .unwrap();
        let s: Vec<String> = p.iter().map(|c| c.args.join(" ")).collect();
        assert_eq!(
            s,
            ["mousemove 1 2", "mousedown 1", "mousemove 3 4", "mouseup 1"]
        );
        let p = mouse_plan(Platform::Linux, MouseAction::Scroll, None, None, (0, -3)).unwrap();
        assert_eq!(p[0].args, ["click", "--repeat", "3", "4"]);
        assert!(mouse_plan(Platform::Linux, MouseAction::Scroll, None, None, (0, 0)).is_err());
        assert!(mouse_plan(Platform::Linux, MouseAction::Click, None, None, (0, 0)).is_err());
        assert!(mouse_plan(
            Platform::Mac,
            MouseAction::Scroll,
            Some((1, 1)),
            None,
            (0, 1)
        )
        .is_err());
        let p = mouse_plan(
            Platform::Mac,
            MouseAction::Drag,
            Some((1, 2)),
            Some((3, 4)),
            (0, 0),
        )
        .unwrap();
        assert_eq!(p[0].args, ["dd:1,2", "m:3,4", "du:3,4"]);
    }

    #[test]
    fn key_plans() {
        let p = key_plan(Platform::Mac, "cmd+shift+s").unwrap();
        assert_eq!(
            p[0].args[1],
            "tell application \"System Events\" to keystroke \"s\" using {command down, shift down}"
        );
        let p = key_plan(Platform::Mac, "Return").unwrap();
        assert!(p[0].args[1].ends_with("key code 36"));
        let p = key_plan(Platform::Mac, "f5").unwrap();
        assert!(p[0].args[1].ends_with("key code 96"));
        let p = key_plan(Platform::Linux, "ctrl+alt+Delete").unwrap();
        assert_eq!(p[0].args, ["key", "--", "ctrl+alt+Delete"]);
        let p = key_plan(Platform::Linux, "cmd+pagedown").unwrap();
        assert_eq!(p[0].args[2], "super+Next");
        let p = key_plan(Platform::Mac, "\"").unwrap();
        assert!(p[0].args[1].contains("keystroke \"\\\"\""));
        assert!(key_plan(Platform::Linux, "ctrl+").is_err());
        assert!(key_plan(Platform::Linux, "hyper+a").is_err());
        assert!(key_plan(Platform::Linux, "a b; rm").is_err());
    }

    #[test]
    fn type_plans_escape() {
        let p = type_plan(Platform::Mac, "say \"hi\"\\\nnext").unwrap();
        let a = &p[0].args;
        assert!(a.contains(&"keystroke \"say \\\"hi\\\"\\\\\"".to_string()));
        assert!(a.contains(&"key code 36".to_string()));
        assert!(a.contains(&"keystroke \"next\"".to_string()));
        let p = type_plan(Platform::Linux, "-rf $(x)").unwrap();
        assert_eq!(p[0].args, ["type", "--delay", "12", "--", "-rf $(x)"]);
        assert!(type_plan(Platform::Linux, "").is_err());
        assert!(type_plan(Platform::Linux, "a\u{1b}b").is_err());
        assert!(type_plan(Platform::Linux, &"x".repeat(MAX_TYPE_CHARS + 1)).is_err());
    }

    #[test]
    fn parse_sizes_and_png() {
        assert_eq!(
            parse_screen_size(Platform::Mac, "0, 0, 1512, 982\n"),
            Some((1512, 982))
        );
        assert_eq!(
            parse_screen_size(Platform::Linux, "1920 1080\n"),
            Some((1920, 1080))
        );
        assert_eq!(parse_screen_size(Platform::Linux, "junk"), None);
        assert_eq!(png_dims(&png(3, 4)), Some((3, 4)));
        assert_eq!(png_dims(b"nope"), None);
    }

    #[tokio::test]
    async fn bad_input_is_reported_not_run() {
        let fake = Arc::new(Fake::default());
        let (t, _d) = mk(Platform::Linux, fake.clone(), r#"{"enabled":true}"#);
        for inp in [
            json!({"action":"click","x":5}),
            json!({"action":"click","x":-1,"y":0}),
            json!({"action":"teleport"}),
            json!({"action":"click","x":"a","y":1}),
        ] {
            let o = by(&t, "computer_mouse").call(inp).await;
            assert!(o.is_error);
        }
        let o = by(&t, "computer_keyboard")
            .call(json!({"action":"smash"}))
            .await;
        assert!(o.is_error);
        assert!(fake.log.lock().unwrap().is_empty());
    }
}
