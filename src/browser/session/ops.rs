//! The wider ops of the `browser` tool: hover, drag, fill, select_option, upload, dialog,
//! console, the gated `cdp` op, the wait variants, screenshot options and the change report.
use super::*;

/// Screenshot size bounds (`max_dim`), in pixels.
const SHOT_MIN_DIM: f64 = 64.0;
const SHOT_MAX_DIM: f64 = 4096.0;
/// Longest side of a magnified region when the caller gave no `max_dim`.
const REGION_DEFAULT_DIM: f64 = 2000.0;
const MAX_FILL_CHARS: usize = 1000;
const UPLOAD_MAX_FILES: usize = 100;
const UPLOAD_MAX_BYTES: u64 = 25 * 1024 * 1024;

fn is_ref(s: &str) -> bool {
    let rest = match s.strip_prefix('f') {
        Some(t) => {
            let d = t.trim_start_matches(|c: char| c.is_ascii_digit());
            if d.len() == t.len() {
                return false;
            }
            d
        }
        None => s,
    };
    rest.strip_prefix('e')
        .map(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

/// The valid optional screenshot arguments and a note for each one left out. No option makes a
/// screenshot fail: a bad one is skipped, and giving more than one of full/ref/region drops all.
#[derive(Debug, Default, PartialEq)]
pub(super) struct ShotOpts {
    pub full: bool,
    pub max_dim: Option<f64>,
    pub ref_: Option<String>,
    pub region: Option<[f64; 4]>,
    pub inline: bool,
    pub notes: Vec<String>,
}

pub(super) fn shot_options(args: &Value) -> ShotOpts {
    let mut o = ShotOpts {
        inline: true,
        ..Default::default()
    };
    let full = args.get("full").or_else(|| args.get("full_page"));
    match full {
        None | Some(Value::Null) => {}
        Some(Value::Bool(b)) => o.full = *b,
        Some(_) => o
            .notes
            .push("`full` ignored: it must be true or false".into()),
    }
    match args.get("max_dim") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_f64() {
            Some(n) if (SHOT_MIN_DIM..=SHOT_MAX_DIM).contains(&n) => o.max_dim = Some(n.floor()),
            _ => o.notes.push(format!(
                "`max_dim` ignored: it must be {SHOT_MIN_DIM:.0} to {SHOT_MAX_DIM:.0} pixels"
            )),
        },
    }
    match args.get("ref") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_str().filter(|r| is_ref(r)) {
            Some(r) => o.ref_ = Some(r.to_string()),
            None => o
                .notes
                .push("`ref` ignored: it is not a ref from a snapshot".into()),
        },
    }
    match args.get("region") {
        None | Some(Value::Null) => {}
        Some(v) => {
            let b: Option<Vec<f64>> = v
                .as_array()
                .filter(|a| a.len() == 4)
                .and_then(|a| a.iter().map(Value::as_f64).collect());
            match b {
                Some(b) if b[0] >= 0.0 && b[1] >= 0.0 && b[2] > 0.0 && b[3] > 0.0 => {
                    o.region = Some([b[0], b[1], b[2], b[3]])
                }
                _ => o.notes.push(
                    "`region` ignored: it needs [x, y, width, height] with x, y >= 0 and width, height > 0, in the same page pixels as click x,y".into(),
                ),
            }
        }
    }
    // `inline: false` keeps the picture out of the result (the saved path is still reported).
    if let Some(Value::Bool(false)) = args.get("inline") {
        o.inline = false;
    }
    let chosen: Vec<&str> = [
        ("full", o.full),
        ("ref", o.ref_.is_some()),
        ("region", o.region.is_some()),
    ]
    .iter()
    .filter(|(_, on)| *on)
    .map(|(n, _)| *n)
    .collect();
    if chosen.len() > 1 {
        o.full = false;
        o.ref_ = None;
        o.region = None;
        let names: Vec<String> = chosen.iter().map(|n| format!("`{n}`")).collect();
        o.notes.push(format!(
            "{} ignored: give only one of `full`, `ref` and `region`",
            names.join(", ")
        ));
    }
    o
}

/// Scale that fits `longest` css pixels into `max_dim` device pixels (never above 1 unless a
/// region is magnified, which passes its own cap).
fn fit_scale(longest: f64, max_dim: Option<f64>, cap: f64) -> f64 {
    match max_dim {
        Some(m) if longest > 0.0 => (m / longest).min(cap),
        _ => 1.0f64.min(cap),
    }
}

impl Session {
    // ------------------------------------------------------------------ geometry

    /// A point from `ref` or `x`/`y` (names prefixed by `pre`, e.g. `to_`).
    async fn point(
        &self,
        cdp: &Arc<Cdp>,
        tab: &Tab,
        input: &Value,
        pre: &str,
    ) -> R_<(f64, f64, String)> {
        if let Some(r) = s_arg(input, &format!("{pre}ref")) {
            let b = self
                .script(cdp, tab, "refbox", json!({"ref": r}), js::REF_BOX)
                .await?;
            if let Some(e) = b["error"].as_str() {
                return Err(ref_error(e, r));
            }
            return Ok((
                b["x"].as_f64().unwrap_or(0.0),
                b["y"].as_f64().unwrap_or(0.0),
                format!("ref {r}"),
            ));
        }
        match (
            input[format!("{pre}x")].as_f64(),
            input[format!("{pre}y")].as_f64(),
        ) {
            (Some(x), Some(y)) => Ok((x, y, format!("({x:.0}, {y:.0})"))),
            _ => Err(refuse(
                "bad_args",
                format!("needs a `{pre}ref` from the latest snapshot, or `{pre}x` and `{pre}y`"),
            )),
        }
    }

    async fn mouse(&self, cdp: &Arc<Cdp>, tab: &Tab, params: Value) -> R_<()> {
        cdp.call("Input.dispatchMouseEvent", params, Some(&tab.session_id))
            .await
            .map(|_| ())
            .map_err(|e| refuse("input_failed", e))
    }

    // ------------------------------------------------------------------ pointer ops

    pub(super) async fn hover(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let (x, y, what) = self.point(cdp, &tab, input, "").await?;
        self.mouse(cdp, &tab, json!({"type": "mouseMoved", "x": x, "y": y}))
            .await?;
        self.settle(cdp, &tab).await?;
        Ok(format!("Hovered {what}{}", dialog_suffix(&tab)))
    }

    pub(super) async fn drag(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let (x, y, from) = self.point(cdp, &tab, input, "").await?;
        let (tx, ty, to) = self.point(cdp, &tab, input, "to_").await?;
        self.mouse(cdp, &tab, json!({"type": "mouseMoved", "x": x, "y": y}))
            .await?;
        self.mouse(
            cdp,
            &tab,
            json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}),
        )
        .await?;
        // Stepped moves with the button held, so the page sees a drag and not a teleport.
        const STEPS: u32 = 8;
        for i in 1..=STEPS {
            let f = f64::from(i) / f64::from(STEPS);
            self.mouse(
                cdp,
                &tab,
                json!({"type": "mouseMoved", "x": x + (tx - x) * f, "y": y + (ty - y) * f,
                       "button": "left", "buttons": 1}),
            )
            .await?;
        }
        self.mouse(
            cdp,
            &tab,
            json!({"type": "mouseReleased", "x": tx, "y": ty, "button": "left", "buttons": 0, "clickCount": 1}),
        )
        .await?;
        self.settle(cdp, &tab).await?;
        Ok(format!("Dragged {from} to {to}{}", dialog_suffix(&tab)))
    }

    // ------------------------------------------------------------------ fields

    /// Type into a field with real key presses (for a framework-managed field that ignores
    /// `type`'s inserted text), then fire `input` and `change`. Refused where `type` is.
    pub(super) async fn fill(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("bad_args", "fill needs `text`"))?;
        if text.chars().count() > MAX_FILL_CHARS {
            return Err(refuse(
                "bad_args",
                format!("fill takes at most {MAX_FILL_CHARS} characters; use `type` for more"),
            ));
        }
        let r = s_arg(input, "ref").ok_or_else(|| refuse("bad_args", "fill needs a `ref`"))?;
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let clear = input["clear"].as_bool().unwrap_or(true);
        let f = self
            .script(
                cdp,
                &tab,
                "focus",
                json!({"ref": r, "clear": clear}),
                js::FOCUS,
            )
            .await?;
        if let Some(e) = f["error"].as_str() {
            return Err(ref_error(e, r));
        }
        let a = self.check_focus(cdp, &tab).await?;
        if !a["editable"].as_bool().unwrap_or(false) {
            return Err(refuse(
                "not_editable",
                "nothing editable has focus; pass the `ref` of a text field",
            ));
        }
        if clear {
            self.key(cdp, &tab, "Backspace", false).await?;
        }
        let sid = Some(tab.session_id.as_str());
        for c in text.chars() {
            if c == '\n' {
                self.key(cdp, &tab, "Enter", false).await?;
                continue;
            }
            let s = c.to_string();
            let vk = c.to_ascii_uppercase() as i64;
            cdp.call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyDown", "key": s, "text": s, "unmodifiedText": s,
                       "windowsVirtualKeyCode": if c.is_ascii() { vk } else { 0 }}),
                sid,
            )
            .await
            .map_err(|e| refuse("input_failed", e))?;
            cdp.call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyUp", "key": s, "windowsVirtualKeyCode": if c.is_ascii() { vk } else { 0 }}),
                sid,
            )
            .await
            .map_err(|e| refuse("input_failed", e))?;
        }
        self.script(cdp, &tab, "fillfinish", json!({}), js::FILL_FINISH)
            .await?;
        self.settle(cdp, &tab).await?;
        Ok(format!(
            "Filled {} characters into {r}{}",
            text.chars().count(),
            dialog_suffix(&tab)
        ))
    }

    pub(super) async fn select_option(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let r =
            s_arg(input, "ref").ok_or_else(|| refuse("bad_args", "select_option needs a `ref`"))?;
        let values: Vec<String> = match input.get("values").or_else(|| input.get("value")) {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
            Some(Value::String(s)) => vec![s.clone()],
            _ => vec![],
        };
        if values.is_empty() {
            return Err(refuse(
                "bad_args",
                "select_option needs `values` (option values or visible texts)",
            ));
        }
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let v = self
            .script(
                cdp,
                &tab,
                "select",
                json!({"ref": r, "values": values}),
                js::SELECT,
            )
            .await?;
        if let Some(e) = v["error"].as_str() {
            return Err(match e {
                "not_a_select" => refuse("not_a_select", format!("`{r}` is not a <select>")),
                "no_such_option" => refuse(
                    "no_such_option",
                    format!(
                        "`{r}` has no option `{}`",
                        changes::clean(v["option"].as_str().unwrap_or(""), 60)
                    ),
                ),
                "option_disabled" => refuse(
                    "option_disabled",
                    format!(
                        "option `{}` is disabled",
                        changes::clean(v["option"].as_str().unwrap_or(""), 60)
                    ),
                ),
                "not_multiple" => refuse("not_multiple", format!("`{r}` takes a single value")),
                other => ref_error(other, r),
            });
        }
        self.settle(cdp, &tab).await?;
        let sel: Vec<String> = v["selected"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|t| changes::clean(t, 60)))
                    .collect()
            })
            .unwrap_or_default();
        Ok(format!(
            "Selected {} in {r}{}",
            sel.join(", "),
            dialog_suffix(&tab)
        ))
    }

    // ------------------------------------------------------------------ upload

    pub(super) async fn upload(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let r = s_arg(input, "ref").ok_or_else(|| {
            refuse(
                "bad_args",
                "upload needs the `ref` of a file field the snapshot shows",
            )
        })?;
        let paths: Vec<String> = match input.get("path") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
            _ => vec![],
        };
        if paths.is_empty() || paths.len() > 10 {
            return Err(refuse(
                "bad_args",
                "upload needs `path`: one absolute path or a list of up to 10",
            ));
        }
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let chk = self
            .script(cdp, &tab, "filecheck", json!({"ref": r}), js::FILE_CHECK)
            .await?;
        if let Some(e) = chk["error"].as_str() {
            return Err(match e {
                "not_file_input" => refuse("not_file_input", format!("`{r}` is not a file field")),
                "disabled" => refuse("disabled", format!("`{r}` is disabled")),
                other => ref_error(other, r),
            });
        }
        let directory = chk["directory"].as_bool().unwrap_or(false);
        let multiple = chk["multiple"].as_bool().unwrap_or(false) || directory;
        let files = collect_upload_files(&paths, directory)?;
        if files.len() > 1 && !multiple {
            return Err(refuse(
                "not_multiple",
                format!("`{r}` takes one file; {} were given", files.len()),
            ));
        }
        let ev = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression": js::script("filenode", &json!({"ref": r}), js::FILE_NODE), "returnByValue": false}),
                Some(&tab.session_id),
            )
            .await
            .map_err(|e| refuse("page_error", e))?;
        let oid = ev["result"]["objectId"].as_str().ok_or_else(|| {
            refuse(
                "stale_ref",
                format!("`{r}` is not on the page any more; take a new snapshot"),
            )
        })?;
        cdp.call(
            "DOM.setFileInputFiles",
            json!({"objectId": oid, "files": files.iter().map(|f| f.to_string_lossy()).collect::<Vec<_>>()}),
            Some(&tab.session_id),
        )
        .await
        .map_err(|e| refuse("upload_failed", e))?;
        self.settle(cdp, &tab).await?;
        let names: Vec<String> = files
            .iter()
            .take(5)
            .filter_map(|f| {
                f.file_name()
                    .map(|n| changes::clean(&n.to_string_lossy(), 60))
            })
            .collect();
        Ok(format!(
            "Uploaded {} file(s) into {r}: {}{}",
            files.len(),
            names.join(", "),
            if files.len() > 5 { ", ..." } else { "" }
        ))
    }

    // ------------------------------------------------------------------ dialog and console

    pub(super) async fn dialog(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let tab = self.active(cdp, st).await?;
        let open = dialog_of(&tab);
        let action = s_arg(input, "action");
        let Some(d) = open else {
            return Ok("No JavaScript dialog is open".into());
        };
        let desc = format!(
            "{} dialog: \"{}\"",
            changes::clean(d["type"].as_str().unwrap_or("alert"), 30),
            changes::clean(d["message"].as_str().unwrap_or(""), 160)
        );
        let Some(action) = action else {
            return Ok(format!(
                "Open {desc}\nAnswer it with `dialog` {{action: accept|dismiss, text?}}"
            ));
        };
        let accept = match action {
            "accept" => true,
            "dismiss" => false,
            other => {
                return Err(refuse(
                    "bad_args",
                    format!("unknown dialog action `{other}` (accept, dismiss)"),
                ))
            }
        };
        let mut p = json!({"accept": accept});
        if accept {
            if let Some(t) = input.get("text").and_then(Value::as_str) {
                p["promptText"] = json!(t);
            }
        }
        cdp.call("Page.handleJavaScriptDialog", p, Some(&tab.session_id))
            .await
            .map_err(|e| refuse("dialog_failed", e))?;
        if let Ok(mut g) = tab.dialog.lock() {
            *g = None;
        }
        self.settle(cdp, &tab).await?;
        Ok(format!(
            "{} the {desc}",
            if accept { "Accepted" } else { "Dismissed" }
        ))
    }

    pub(super) async fn console(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let tab = self.active(cdp, st).await?;
        let limit = input["limit"]
            .as_u64()
            .unwrap_or(50)
            .clamp(1, CONSOLE_KEEP as u64) as usize;
        let lines: Vec<String> = tab
            .console
            .lock()
            .map(|c| c.iter().rev().take(limit).cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        if lines.is_empty() {
            return Ok("The console is empty".into());
        }
        let mut out = String::new();
        for l in lines.iter().rev() {
            out.push_str(&changes::clean(l, 500));
            out.push('\n');
        }
        Ok(format!(
            "Console ({} line(s), oldest first):\n{}",
            lines.len(),
            out.trim_end()
        ))
    }

    // ------------------------------------------------------------------ cdp

    /// One raw DevTools command on the current tab. The tool asks the person before every call
    /// (`always_ask`); methods that would bypass the URL gate, reach other targets or read the
    /// browser's cookie jar are refused outright.
    pub(super) async fn cdp_op(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let method =
            s_arg(input, "method").ok_or_else(|| refuse("bad_args", "cdp needs `method`"))?;
        if let Some(why) = cdp_refusal(method) {
            return Err(refuse("cdp_refused", why));
        }
        let params = input.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Err(refuse("bad_args", "cdp `params` must be an object"));
        }
        for k in ["sessionId", "session_id", "_response_timeout"] {
            if params.get(k).is_some() {
                return Err(refuse(
                    "cdp_refused",
                    format!("param `{k}` is not accepted"),
                ));
            }
        }
        if let Some(t) = params.get("targetId").and_then(Value::as_str) {
            if !st.tabs.iter().any(|x| x.target_id == t) {
                return Err(refuse(
                    "cdp_refused",
                    "params.targetId must be one of your tabs",
                ));
            }
        }
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let r = cdp
            .call(method, params, Some(&tab.session_id))
            .await
            .map_err(|e| refuse("cdp_failed", e))?;
        let text = crate::redact::redact(&serde_json::to_string(&r).unwrap_or_default());
        let text = clean_text(&text);
        Ok(if text.chars().count() > 20_000 {
            let cut: String = text.chars().take(20_000).collect();
            format!("{cut}\n[truncated]")
        } else {
            text
        })
    }

    // ------------------------------------------------------------------ waits

    /// `wait_for {text | textGone | time (seconds) | load, timeout_ms?}`.
    pub(super) async fn wait_for(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let ms = input["timeout_ms"].as_u64().unwrap_or(10_000).min(30_000);
        let tab = self.active(cdp, st).await?;
        if let Some(secs) = input.get("time").and_then(Value::as_f64) {
            let secs = secs.clamp(0.0, 30.0);
            tokio::time::sleep(Duration::from_millis((secs * 1000.0) as u64)).await;
            return Ok(format!("Waited {secs} s"));
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        let (kind, text) = if input.get("load").and_then(Value::as_bool).unwrap_or(false) {
            ("load", "")
        } else if let Some(t) = s_arg(input, "textGone").or_else(|| s_arg(input, "text_gone")) {
            ("gone", t)
        } else if let Some(t) = s_arg(input, "text") {
            ("text", t)
        } else {
            return Err(refuse(
                "bad_args",
                "wait_for needs `text`, `textGone`, `time` (seconds) or `load`",
            ));
        };
        loop {
            self.guard(cdp, &tab).await?;
            let done = match kind {
                "load" => {
                    let v = self
                        .script(cdp, &tab, "loadstate", json!({}), js::LOAD_STATE)
                        .await?;
                    v["ready"] == "complete"
                }
                "gone" => !self
                    .script(cdp, &tab, "hastext", json!({"text": text}), js::HAS_TEXT)
                    .await?
                    .as_bool()
                    .unwrap_or(false),
                _ => self
                    .script(cdp, &tab, "hastext", json!({"text": text}), js::HAS_TEXT)
                    .await?
                    .as_bool()
                    .unwrap_or(false),
            };
            if done {
                return Ok(match kind {
                    "load" => "The page finished loading".to_string(),
                    "gone" => format!("`{text}` is gone"),
                    _ => format!("Found `{text}`"),
                });
            }
            if std::time::Instant::now() >= deadline {
                return Err(refuse(
                    "timeout",
                    match kind {
                        "load" => format!("the page did not finish loading within {ms} ms"),
                        "gone" => format!("`{text}` was still there after {ms} ms"),
                        _ => format!("`{text}` did not appear within {ms} ms"),
                    },
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// `wait_for_element {selector, visible?, timeout? (s)}`.
    pub(super) async fn wait_for_element(
        &self,
        cdp: &Arc<Cdp>,
        st: &mut State,
        input: &Value,
    ) -> R {
        let sel = s_arg(input, "selector")
            .ok_or_else(|| refuse("bad_args", "wait_for_element needs a CSS `selector`"))?;
        let visible = input["visible"].as_bool().unwrap_or(false);
        let secs = input["timeout"].as_f64().unwrap_or(10.0).clamp(0.1, 30.0);
        let tab = self.active(cdp, st).await?;
        let deadline = std::time::Instant::now() + Duration::from_millis((secs * 1000.0) as u64);
        loop {
            self.guard(cdp, &tab).await?;
            let v = self
                .script(
                    cdp,
                    &tab,
                    "elementwait",
                    json!({"selector": sel, "visible": visible}),
                    js::ELEMENT_WAIT,
                )
                .await
                .map_err(|e| {
                    if e.contains("not a valid selector") || e.contains("SyntaxError") {
                        refuse("bad_args", "`selector` is not a valid CSS selector")
                    } else {
                        e
                    }
                })?;
            if v.as_bool().unwrap_or(false) {
                return Ok(format!(
                    "`{}` is {}",
                    changes::clean(sel, 80),
                    if visible { "visible" } else { "on the page" }
                ));
            }
            if std::time::Instant::now() >= deadline {
                return Err(refuse(
                    "timeout",
                    format!(
                        "`{}` did not appear within {secs} s",
                        changes::clean(sel, 80)
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// `wait_for_network_idle {timeout? (s), idle_ms?}`: the document is complete and no new
    /// resource has been requested for `idle_ms`.
    pub(super) async fn wait_for_network_idle(
        &self,
        cdp: &Arc<Cdp>,
        st: &mut State,
        input: &Value,
    ) -> R {
        let secs = input["timeout"].as_f64().unwrap_or(10.0).clamp(0.1, 30.0);
        let idle = Duration::from_millis(input["idle_ms"].as_u64().unwrap_or(500).clamp(50, 5000));
        let tab = self.active(cdp, st).await?;
        let started = std::time::Instant::now();
        let deadline = started + Duration::from_millis((secs * 1000.0) as u64);
        let mut last_n = u64::MAX;
        let mut quiet_since = std::time::Instant::now();
        loop {
            self.guard(cdp, &tab).await?;
            let v = self
                .script(cdp, &tab, "loadstate", json!({}), js::LOAD_STATE)
                .await?;
            let n = v["n"].as_u64().unwrap_or(0);
            let complete = v["ready"] == "complete";
            if n != last_n || !complete {
                last_n = n;
                quiet_since = std::time::Instant::now();
            } else if quiet_since.elapsed() >= idle {
                return Ok(format!(
                    "The network is idle ({} ms without new requests)",
                    idle.as_millis()
                ));
            }
            if std::time::Instant::now() >= deadline {
                return Err(refuse(
                    "timeout",
                    format!("the network was still busy after {secs} s"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // ------------------------------------------------------------------ screenshot

    pub(super) async fn screenshot(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let opts = shot_options(input);
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        self.secret_guard(cdp, &tab).await?;
        let sid = Some(tab.session_id.as_str());
        let metrics = cdp
            .call("Page.getLayoutMetrics", json!({}), sid)
            .await
            .map_err(|e| refuse("screenshot_failed", e))?;
        let vp = &metrics["cssVisualViewport"];
        let (page_x, page_y) = (
            vp["pageX"].as_f64().unwrap_or(0.0),
            vp["pageY"].as_f64().unwrap_or(0.0),
        );
        let mut params = json!({"format": "png"});
        let mut notes = opts.notes.clone();
        if opts.full {
            let w = metrics["cssContentSize"]["width"]
                .as_f64()
                .unwrap_or(1280.0)
                .clamp(1.0, 8000.0);
            let h = metrics["cssContentSize"]["height"]
                .as_f64()
                .unwrap_or(800.0)
                .clamp(1.0, 8000.0);
            let scale = fit_scale(w.max(h), opts.max_dim, 1.0);
            params["captureBeyondViewport"] = json!(true);
            params["clip"] = json!({"x": 0, "y": 0, "width": w, "height": h, "scale": scale});
        } else if let Some(r) = &opts.ref_ {
            let b = self
                .script(cdp, &tab, "refrect", json!({"ref": r}), js::REF_RECT)
                .await?;
            if let Some(e) = b["error"].as_str() {
                return Err(ref_error(e, r));
            }
            let (w, h) = (
                b["w"].as_f64().unwrap_or(1.0),
                b["h"].as_f64().unwrap_or(1.0),
            );
            let scale = fit_scale(w.max(h), opts.max_dim, 1.0);
            params["captureBeyondViewport"] = json!(true);
            params["clip"] =
                json!({"x": b["x"], "y": b["y"], "width": w, "height": h, "scale": scale});
        } else if let Some([x, y, w, h]) = opts.region {
            // Magnified up to 4x to read small text, then fitted to max_dim.
            let dim = opts.max_dim.unwrap_or(REGION_DEFAULT_DIM);
            let scale = (dim / w.max(h)).min(4.0);
            if scale < 1.0 {
                notes.push("`region` is larger than `max_dim`: the picture is reduced".into());
            }
            params["captureBeyondViewport"] = json!(true);
            params["clip"] =
                json!({"x": x + page_x, "y": y + page_y, "width": w, "height": h, "scale": scale});
        } else if let Some(m) = opts.max_dim {
            let w = vp["clientWidth"].as_f64().unwrap_or(1280.0);
            let h = vp["clientHeight"].as_f64().unwrap_or(800.0);
            let scale = fit_scale(w.max(h), Some(m), 1.0);
            if scale < 1.0 {
                params["clip"] =
                    json!({"x": page_x, "y": page_y, "width": w, "height": h, "scale": scale});
            }
        }
        let mut format = "png";
        let mut bytes = self.capture(cdp, &tab, &params).await?;
        if bytes.len() > MAX_IMAGE_BYTES {
            params["format"] = json!("jpeg");
            params["quality"] = json!(60);
            format = "jpeg";
            bytes = self.capture(cdp, &tab, &params).await?;
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(refuse(
                    "screenshot_failed",
                    "the image exceeds the model's size limit even as JPEG; try a smaller `max_dim`, a `region` or no `full`",
                ));
            }
        }
        // Judge the page again after the capture: it may have navigated or revealed a secret.
        self.guard(cdp, &tab).await?;
        self.secret_guard(cdp, &tab).await?;
        st.shots += 1;
        let ext = if format == "png" { "png" } else { "jpg" };
        let name = format!(
            "shot-{}-{:03}.{ext}",
            chrono::Utc::now().format("%Y%m%dT%H%M%S"),
            st.shots
        );
        std::fs::create_dir_all(&self.shot_dir).map_err(|e| refuse("screenshot_failed", e))?;
        let path = self.shot_dir.join(&name);
        write_private(&path, &bytes).map_err(|e| refuse("screenshot_failed", e))?;
        let dims = if format == "png" {
            png_dims(&bytes)
        } else {
            None
        };
        st.last_shot = Some(path.clone());
        let mut out = format!(
            "Screenshot saved to {}{} ({} bytes)",
            path.display(),
            dims.map(|(w, h)| format!(" {w}x{h}")).unwrap_or_default(),
            bytes.len(),
        );
        for n in &notes {
            out.push_str(&format!("\nwarning: {n}"));
        }
        if opts.inline {
            out.push('\n');
            out.push_str(&encode_image(format, &bytes));
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ change report

    pub(super) async fn glance(&self, cdp: &Arc<Cdp>, tab: &Tab) -> Option<changes::Census> {
        if dialog_of(tab).is_some() {
            return None;
        }
        let raw = tokio::time::timeout(
            Duration::from_secs(4),
            self.script(cdp, tab, "glance", json!({}), js::GLANCE),
        )
        .await
        .ok()?
        .ok()?;
        changes::census(&raw)
    }

    /// Append the `changes` report to a click/type/select_option answer.
    pub(super) async fn with_changes(
        &self,
        cdp: &Arc<Cdp>,
        st: &State,
        before: Option<changes::Census>,
        mut msg: String,
    ) -> String {
        let Some(tab) = st.tabs.get(st.active) else {
            return msg;
        };
        if let Some(d) = dialog_of(tab) {
            msg.push_str(&format!("\nchanges: {}", changes::dialog_report(&d)));
            return msg;
        }
        let after = tokio::time::timeout(Duration::from_secs(8), self.glance(cdp, tab))
            .await
            .ok()
            .flatten();
        match (before, after) {
            (Some(b), Some(a)) => msg.push_str(&format!("\nchanges: {}", changes::diff(&b, &a))),
            _ => msg.push_str(
                "\nwarning: the page could not be read for the change report; take a snapshot to check",
            ),
        }
        msg
    }

    // ------------------------------------------------------------------ contexts

    /// A private browser context for this chat, seeded with the opted-in credential cookies.
    pub(super) async fn new_context(&self, cdp: &Arc<Cdp>) -> R_<String> {
        let c = cdp
            .call(
                "Target.createBrowserContext",
                json!({"disposeOnDetach": false}),
                None,
            )
            .await
            .map_err(|e| refuse("tab_failed", e))?;
        let id = c["browserContextId"]
            .as_str()
            .ok_or_else(|| refuse("tab_failed", "no browserContextId"))?
            .to_string();
        let cookies = credential_cookies(&self.settings);
        if !cookies.is_empty() {
            let _ = cdp
                .call(
                    "Storage.setCookies",
                    json!({"cookies": cookies, "browserContextId": id}),
                    None,
                )
                .await;
        }
        Ok(id)
    }
}

/// Cookies from `browser.credentials.file` for the listed domains, when the person opted in. A
/// cookie is a session cookie here (no `expires`), so nothing outlives the context.
pub(super) fn credential_cookies(s: &Settings) -> Vec<Value> {
    if !s.credentials_enabled || s.credential_domains.is_empty() {
        return vec![];
    }
    let Some(f) = &s.credentials_file else {
        return vec![];
    };
    let Ok(text) = std::fs::read_to_string(f) else {
        return vec![];
    };
    let Ok(Value::Array(all)) = serde_json::from_str::<Value>(&text) else {
        return vec![];
    };
    all.into_iter()
        .filter_map(|mut c| {
            let o = c.as_object_mut()?;
            o.get("name")?.as_str()?;
            o.get("value")?.as_str()?;
            let dom = o
                .get("domain")
                .and_then(Value::as_str)
                .or_else(|| {
                    o.get("url")
                        .and_then(Value::as_str)
                        .and_then(|u| u.split("//").nth(1))
                })?
                .trim_start_matches('.')
                .split('/')
                .next()?
                .to_ascii_lowercase();
            let covered = s
                .credential_domains
                .iter()
                .any(|d| dom == *d || dom.ends_with(&format!(".{d}")));
            if !covered {
                return None;
            }
            o.remove("expires");
            Some(c)
        })
        .collect()
}

/// Why a raw DevTools method is refused, if it is.
pub(in crate::browser) fn cdp_refusal(method: &str) -> Option<String> {
    let domain = method.split('.').next().unwrap_or("");
    if matches!(
        domain,
        "Target" | "Browser" | "Fetch" | "Security" | "SystemInfo" | "IO"
    ) {
        return Some(format!(
            "`{domain}.*` commands are not available (they reach other tabs or the URL gate)"
        ));
    }
    if matches!(
        method,
        "Network.getCookies"
            | "Network.getAllCookies"
            | "Storage.getCookies"
            | "Network.setCookie"
            | "Network.setCookies"
            | "Storage.setCookies"
            | "Page.navigate"
            | "Page.navigateToHistoryEntry"
            | "Page.setDocumentContent"
            | "Page.close"
            | "Page.crash"
            | "Network.setRequestInterception"
            | "Network.enable"
    ) {
        return Some(format!(
            "`{method}` is not available (use navigate, or ask the person to handle cookies)"
        ));
    }
    None
}

/// Files for an upload: each path is a file, a folder (only into a folder field) or a glob;
/// links are skipped; protected locations are refused; at most 100 files and 25 MiB in all.
pub(super) fn collect_upload_files(
    paths: &[String],
    directory_field: bool,
) -> R_<Vec<std::path::PathBuf>> {
    let gate = crate::tools::gate::Gate::new(
        crate::tools::gate::Mode::Auto,
        std::env::current_dir().unwrap_or_else(|_| ".".into()),
    );
    let mut out: Vec<std::path::PathBuf> = Vec::new();
    for raw in paths {
        let expanded = if let Some(rest) = raw.strip_prefix("~/") {
            dirs::home_dir()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| raw.into())
        } else {
            raw.into()
        };
        let p: std::path::PathBuf = expanded;
        if !p.is_absolute() {
            return Err(refuse(
                "bad_args",
                format!("`{raw}` is not an absolute path"),
            ));
        }
        let matches: Vec<std::path::PathBuf> = if raw.contains(['*', '?', '[']) {
            expand_glob(&p)?
        } else {
            vec![p]
        };
        if matches.is_empty() {
            return Err(refuse("not_found", format!("`{raw}` matches no file")));
        }
        for m in matches {
            if gate.is_sensitive(&m) {
                return Err(refuse(
                    "protected_path",
                    format!("`{}` is a protected location", m.display()),
                ));
            }
            let md = std::fs::symlink_metadata(&m)
                .map_err(|_| refuse("not_found", format!("`{}` does not exist", m.display())))?;
            if md.file_type().is_symlink() {
                continue; // links are skipped
            }
            if md.is_dir() {
                if !directory_field {
                    return Err(refuse(
                        "not_a_folder_field",
                        format!(
                            "`{}` is a folder; only a folder field takes one",
                            m.display()
                        ),
                    ));
                }
                for e in walkdir::WalkDir::new(&m)
                    .follow_links(false)
                    .into_iter()
                    .flatten()
                {
                    if e.file_type().is_file() {
                        if gate.is_sensitive(e.path()) {
                            return Err(refuse(
                                "protected_path",
                                format!("`{}` is a protected location", e.path().display()),
                            ));
                        }
                        out.push(e.path().to_path_buf());
                    }
                }
            } else if md.is_file() {
                out.push(m);
            }
        }
    }
    if out.is_empty() {
        return Err(refuse(
            "not_found",
            "no regular file to upload (links are skipped)",
        ));
    }
    if out.len() > UPLOAD_MAX_FILES {
        return Err(refuse(
            "too_many_files",
            format!("at most {UPLOAD_MAX_FILES} files per upload"),
        ));
    }
    let total: u64 = out
        .iter()
        .filter_map(|f| std::fs::metadata(f).ok())
        .map(|m| m.len())
        .sum();
    if total > UPLOAD_MAX_BYTES {
        return Err(refuse("too_large", "the files add up to more than 25 MiB"));
    }
    Ok(out)
}

fn expand_glob(p: &std::path::Path) -> R_<Vec<std::path::PathBuf>> {
    // Walk from the longest glob-free prefix and match the rest with globset.
    let comps: Vec<_> = p.components().collect();
    let first = comps
        .iter()
        .position(|c| c.as_os_str().to_string_lossy().contains(['*', '?', '[']))
        .unwrap_or(comps.len());
    let base: std::path::PathBuf = comps[..first].iter().collect();
    let m = globset::Glob::new(&p.to_string_lossy())
        .map_err(|e| refuse("bad_args", format!("bad glob: {e}")))?
        .compile_matcher();
    let mut v: Vec<std::path::PathBuf> = walkdir::WalkDir::new(&base)
        .follow_links(false)
        .max_depth(8)
        .into_iter()
        .flatten()
        .map(|e| e.into_path())
        .filter(|f| m.is_match(f))
        .take(UPLOAD_MAX_FILES + 1)
        .collect();
    v.sort();
    Ok(v)
}
