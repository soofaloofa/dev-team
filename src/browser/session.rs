//! One agent session's browser: the tabs it opened and the ops it may run on them. Every op
//! passes the URL gate (on the address it asks for and on the page it lands on), the secret
//! guards (no typing into password fields, no screenshots of secrets) and a per-session budget.
use super::cdp::Cdp;
use super::settings::{screenshot_dir, Settings};
use super::{changes, js, launch, urlgate};
use crate::computer_use::{encode_image, MAX_IMAGE_BYTES};
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Settle time after an action that may start a navigation.
const SETTLE: Duration = Duration::from_millis(300);
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);

mod ops;
#[cfg(test)]
pub(super) mod ops_for_tests {
    pub(in crate::browser) use super::ops::cdp_refusal;
}

#[derive(Debug, Clone)]
struct Tab {
    target_id: String,
    session_id: String,
    /// The JavaScript dialog holding the page (`{type, message}`), kept by the tab's listener.
    dialog: Arc<std::sync::Mutex<Option<Value>>>,
    /// Recent console lines, newest last (capped).
    console: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
}

const CONSOLE_KEEP: usize = 200;

#[derive(Default)]
struct State {
    tabs: Vec<Tab>,
    active: usize,
    ops: u32,
    cdp: Option<Arc<Cdp>>,
    shots: u32,
    last_shot: Option<std::path::PathBuf>,
    /// Private browser context of this chat under `browser.isolation: per_session`.
    context_id: Option<String>,
}

pub struct Session {
    pub id: String,
    settings: Settings,
    /// Fixed endpoint (tests, `browser.cdp_url`); `None` launches or reuses a local browser.
    endpoint: Option<String>,
    state: tokio::sync::Mutex<State>,
    shot_dir: std::path::PathBuf,
}

type R = std::result::Result<String, String>;

/// Every op the tool serves.
pub const OPS: &[&str] = &[
    "navigate",
    "back",
    "snapshot",
    "read",
    "click",
    "type",
    "press_key",
    "scroll",
    "wait_for",
    "screenshot",
    "tabs",
    "hover",
    "drag",
    "fill",
    "select_option",
    "upload",
    "dialog",
    "console",
    "cdp",
    "wait_for_element",
    "wait_for_network_idle",
];

fn dialog_of(t: &Tab) -> Option<Value> {
    t.dialog.lock().ok().and_then(|d| d.clone())
}

fn dialog_open_error(d: &Value) -> String {
    refuse(
        "dialog_open",
        format!(
            "a {} dialog is open (\"{}\"); call `dialog` with action accept or dismiss first",
            changes::clean(d["type"].as_str().unwrap_or("alert"), 30),
            changes::clean(d["message"].as_str().unwrap_or(""), 120)
        ),
    )
}

fn refuse(code: &str, why: impl std::fmt::Display) -> String {
    format!("{code}: {why}")
}

fn s_arg<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn clean_text(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(*c, '\u{1}' | '\u{2}' | '\u{1f}'))
        .collect()
}

impl Session {
    pub fn new(id: &str, settings: Settings) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_string(),
            endpoint: settings.cdp_url.clone(),
            settings,
            state: Default::default(),
            shot_dir: screenshot_dir(),
        })
    }

    #[cfg(test)]
    pub fn for_test(
        endpoint: &str,
        shot_dir: &std::path::Path,
        mut settings: Settings,
    ) -> Arc<Self> {
        settings.resolve_dns = false;
        Arc::new(Self {
            id: "t".into(),
            endpoint: Some(endpoint.to_string()),
            settings,
            state: Default::default(),
            shot_dir: shot_dir.to_path_buf(),
        })
    }

    /// Path of the most recent screenshot this session saved.
    pub async fn last_shot(&self) -> Option<std::path::PathBuf> {
        self.state.lock().await.last_shot.clone()
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Run one op; the string is the tool result, `Err` an error result.
    pub async fn run(&self, input: &Value) -> R {
        // KiroCrew's shape nests parameters under `args`; flat parameters win.
        let merged;
        let input = match input.get("args").and_then(Value::as_object) {
            Some(a) => {
                let mut m = input.as_object().cloned().unwrap_or_default();
                m.remove("args");
                for (k, v) in a {
                    m.entry(k.clone()).or_insert_with(|| v.clone());
                }
                merged = Value::Object(m);
                &merged
            }
            None => input,
        };
        let op = s_arg(input, "op").ok_or_else(|| refuse("bad_args", "missing `op`"))?;
        let mut st = self.state.lock().await;
        st.ops += 1;
        if st.ops > self.settings.max_ops {
            return Err(refuse(
                "run_budget",
                format!(
                    "this session already used its {} browser ops",
                    self.settings.max_ops
                ),
            ));
        }
        let cdp = self
            .cdp(&mut st)
            .await
            .map_err(|e| refuse("browser_unavailable", e))?;
        // An open JavaScript dialog holds the page: every op but these fails until it is answered.
        if !matches!(op, "dialog" | "tabs" | "console") {
            if let Some(t) = st.tabs.get(st.active) {
                if let Some(d) = dialog_of(t) {
                    return Err(dialog_open_error(&d));
                }
            }
        }
        let report =
            self.settings.report_changes && matches!(op, "click" | "type" | "select_option");
        let mut before = None;
        if report {
            if let Ok(tab) = self.active(&cdp, &mut st).await {
                before = self.glance(&cdp, &tab).await;
            }
        }
        let res = match op {
            "navigate" => self.navigate(&cdp, &mut st, input).await,
            "back" => self.back(&cdp, &mut st).await,
            "snapshot" => self.snapshot(&cdp, &mut st).await,
            "read" => self.read(&cdp, &mut st).await,
            "click" => self.click(&cdp, &mut st, input).await,
            "type" => self.type_text(&cdp, &mut st, input).await,
            "press_key" => self.press_key(&cdp, &mut st, input).await,
            "scroll" => self.scroll(&cdp, &mut st, input).await,
            "wait_for" => self.wait_for(&cdp, &mut st, input).await,
            "screenshot" => self.screenshot(&cdp, &mut st, input).await,
            "tabs" => self.tabs(&cdp, &mut st, input).await,
            "hover" => self.hover(&cdp, &mut st, input).await,
            "drag" => self.drag(&cdp, &mut st, input).await,
            "fill" => self.fill(&cdp, &mut st, input).await,
            "select_option" => self.select_option(&cdp, &mut st, input).await,
            "upload" => self.upload(&cdp, &mut st, input).await,
            "dialog" => self.dialog(&cdp, &mut st, input).await,
            "console" => self.console(&cdp, &mut st, input).await,
            "cdp" => self.cdp_op(&cdp, &mut st, input).await,
            "wait_for_element" => self.wait_for_element(&cdp, &mut st, input).await,
            "wait_for_network_idle" => self.wait_for_network_idle(&cdp, &mut st, input).await,
            other => Err(refuse(
                "bad_op",
                format!("unknown op `{other}` ({})", OPS.join(", ")),
            )),
        };
        match res {
            Ok(msg) if report => Ok(self.with_changes(&cdp, &st, before, msg).await),
            other => other,
        }
    }

    /// Close every tab this session opened.
    pub async fn close(&self) {
        let mut st = self.state.lock().await;
        if let Some(c) = st.cdp.clone() {
            for t in st.tabs.drain(..) {
                let _ = c
                    .call("Target.closeTarget", json!({"targetId": t.target_id}), None)
                    .await;
            }
        }
        st.active = 0;
        if let (Some(c), Some(id)) = (st.cdp.clone(), st.context_id.take()) {
            let _ = c
                .call(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": id}),
                    None,
                )
                .await;
        }
    }

    async fn cdp(&self, st: &mut State) -> Result<Arc<Cdp>> {
        if let Some(c) = &st.cdp {
            if !c.is_closed() {
                return Ok(c.clone());
            }
            st.tabs.clear(); // the browser went away; its tabs went with it
            st.active = 0;
            st.context_id = None;
        }
        let ep = match &self.endpoint {
            Some(e) => e.clone(),
            None => launch::ensure_endpoint(&self.settings).await?,
        };
        let c = Cdp::connect(&ep).await?;
        st.cdp = Some(c.clone());
        Ok(c)
    }

    // ------------------------------------------------------------------ tabs

    async fn new_tab(&self, cdp: &Arc<Cdp>, st: &mut State) -> R_<usize> {
        if st.tabs.len() >= self.settings.max_tabs {
            return Err(refuse(
                "tab_limit",
                format!("{} tabs are already open; close one", st.tabs.len()),
            ));
        }
        let mut create = json!({"url": "about:blank"});
        if self.settings.per_session {
            if st.context_id.is_none() {
                st.context_id = Some(self.new_context(cdp).await?);
            }
            create["browserContextId"] = json!(st.context_id);
            // A private context gets its own window, apart from the person's tabs.
            create["newWindow"] = json!(true);
        }
        let t = cdp
            .call("Target.createTarget", create, None)
            .await
            .map_err(|e| refuse("tab_failed", e))?;
        let tid = t["targetId"]
            .as_str()
            .ok_or_else(|| refuse("tab_failed", "no targetId"))?
            .to_string();
        let a = cdp
            .call(
                "Target.attachToTarget",
                json!({"targetId": tid, "flatten": true}),
                None,
            )
            .await
            .map_err(|e| refuse("tab_failed", e))?;
        let sid = a["sessionId"]
            .as_str()
            .ok_or_else(|| refuse("tab_failed", "no sessionId"))?
            .to_string();
        cdp.call("Page.enable", json!({}), Some(&sid))
            .await
            .map_err(|e| refuse("tab_failed", e))?;
        self.spawn_request_gate(cdp, &sid);
        let tab = Tab {
            target_id: tid,
            session_id: sid.clone(),
            dialog: Default::default(),
            console: Default::default(),
        };
        spawn_tab_listener(cdp, &tab);
        let _ = cdp.call("Runtime.enable", json!({}), Some(&sid)).await;
        cdp.call(
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*"}]}),
            Some(&sid),
        )
        .await
        .map_err(|e| refuse("tab_failed", e))?;
        st.tabs.push(tab);
        st.active = st.tabs.len() - 1;
        Ok(st.active)
    }

    async fn active(&self, cdp: &Arc<Cdp>, st: &mut State) -> R_<Tab> {
        if st.tabs.is_empty() {
            self.new_tab(cdp, st).await?;
        }
        if st.active >= st.tabs.len() {
            st.active = st.tabs.len() - 1;
        }
        Ok(st.tabs[st.active].clone())
    }

    // ------------------------------------------------------------------ helpers

    async fn eval(&self, cdp: &Arc<Cdp>, tab: &Tab, expr: String) -> R_<Value> {
        if let Some(d) = dialog_of(tab) {
            return Err(dialog_open_error(&d));
        }
        // A dialog that opens mid-call holds the page: the evaluation would hang to the timeout.
        let call = cdp.call(
            "Runtime.evaluate",
            json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
            Some(&tab.session_id),
        );
        tokio::pin!(call);
        let r = loop {
            tokio::select! {
                r = &mut call => break r,
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    if let Some(d) = dialog_of(tab) {
                        return Err(dialog_open_error(&d));
                    }
                }
            }
        }
        .map_err(|e| refuse("page_error", e))?;
        if let Some(ex) = r.get("exceptionDetails") {
            let m = ex["exception"]["description"]
                .as_str()
                .or(ex["text"].as_str())
                .unwrap_or("script error");
            return Err(refuse("page_error", m));
        }
        Ok(r["result"]["value"].clone())
    }

    async fn script(
        &self,
        cdp: &Arc<Cdp>,
        tab: &Tab,
        name: &str,
        arg: Value,
        body: &str,
    ) -> R_<Value> {
        self.eval(cdp, tab, js::script(name, &arg, body)).await
    }

    /// Judge the page the tab is on; a refused page is replaced with a blank one.
    async fn guard(&self, cdp: &Arc<Cdp>, tab: &Tab) -> R_<(String, String)> {
        let v = self.script(cdp, tab, "info", json!({}), js::INFO).await?;
        let url = v["url"].as_str().unwrap_or("").to_string();
        let title = v["title"].as_str().unwrap_or("").to_string();
        if let Some(why) = self.page_refusal(&url).await {
            let _ = cdp
                .call(
                    "Page.navigate",
                    json!({"url": "about:blank"}),
                    Some(&tab.session_id),
                )
                .await;
            return Err(refuse(
                "url_blocked",
                format!("the page landed on `{}` which the URL gate refuses ({why}); the tab was reset to about:blank", host_only(&url)),
            ));
        }
        Ok((url, title))
    }

    async fn page_refusal(&self, url: &str) -> Option<String> {
        url_refusal(&self.settings, url).await
    }

    /// Judge every request the tab makes (redirects, subresources, page-initiated navigations)
    /// before Chrome sends it, not just the URL the top frame ends up on.
    fn spawn_request_gate(&self, cdp: &Arc<Cdp>, sid: &str) {
        let (cdp, settings, sid) = (cdp.clone(), self.settings.clone(), sid.to_string());
        let mut rx = cdp.subscribe();
        tokio::spawn(async move {
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                if ev.method != "Fetch.requestPaused" || ev.session_id.as_deref() != Some(&sid) {
                    continue;
                }
                let (cdp, settings, sid) = (cdp.clone(), settings.clone(), sid.clone());
                tokio::spawn(async move {
                    let Some(rid) = ev.params["requestId"].as_str() else {
                        return;
                    };
                    let url = ev.params["request"]["url"].as_str().unwrap_or("");
                    // Non-http(s) schemes (data:, blob:, about:) cannot reach the network.
                    let local = !(url.starts_with("http://") || url.starts_with("https://"));
                    let blocked = !local && url_refusal(&settings, url).await.is_some();
                    let _ = if blocked {
                        cdp.call(
                            "Fetch.failRequest",
                            json!({"requestId": rid, "errorReason": "BlockedByClient"}),
                            Some(&sid),
                        )
                        .await
                    } else {
                        cdp.call(
                            "Fetch.continueRequest",
                            json!({"requestId": rid}),
                            Some(&sid),
                        )
                        .await
                    };
                });
            }
        });
    }

    async fn settle(&self, cdp: &Arc<Cdp>, tab: &Tab) -> R_<()> {
        tokio::time::sleep(SETTLE).await;
        if dialog_of(tab).is_some() {
            return Ok(()); // the page is held by a dialog; the op result says so
        }
        self.guard(cdp, tab).await.map(|_| ())
    }

    // ------------------------------------------------------------------ ops

    async fn navigate(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let url = s_arg(input, "url")
            .ok_or_else(|| refuse("bad_url", "navigate needs a `url` string"))?;
        if let Some(w) = self.page_refusal(url).await {
            return Err(refuse(
                "url_blocked",
                format!("{w}. Only public http(s) pages and operator-listed loopback origins can be browsed"),
            ));
        }
        let tab = self.active(cdp, st).await?;
        self.go(cdp, &tab, json!({"url": url}), 0).await?;
        let (u, title) = self.guard(cdp, &tab).await?;
        Ok(format!("Navigated to {u}\nTitle: {}", clean_text(&title)))
    }

    /// `Page.navigate` (or history navigation) and wait for the load event.
    async fn go(&self, cdp: &Arc<Cdp>, tab: &Tab, params: Value, history_entry: i64) -> R_<()> {
        let mut rx = cdp.subscribe();
        let r = if history_entry != 0 {
            cdp.call(
                "Page.navigateToHistoryEntry",
                json!({"entryId": history_entry}),
                Some(&tab.session_id),
            )
            .await
        } else {
            cdp.call("Page.navigate", params, Some(&tab.session_id))
                .await
        }
        .map_err(|e| refuse("navigation_failed", e))?;
        if let Some(e) = r.get("errorText").and_then(Value::as_str) {
            return Err(refuse("navigation_failed", e));
        }
        // Same-document navigations carry no loaderId and fire no load event.
        if history_entry == 0 && r.get("loaderId").is_none() {
            return Ok(());
        }
        let sid = tab.session_id.clone();
        let wait = async move {
            while let Ok(ev) = rx.recv().await {
                if ev.method == "Page.loadEventFired"
                    && ev.session_id.as_deref() == Some(sid.as_str())
                {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(LOAD_TIMEOUT, wait).await;
        Ok(())
    }

    async fn back(&self, cdp: &Arc<Cdp>, st: &mut State) -> R {
        let tab = self.active(cdp, st).await?;
        let h = cdp
            .call(
                "Page.getNavigationHistory",
                json!({}),
                Some(&tab.session_id),
            )
            .await
            .map_err(|e| refuse("navigation_failed", e))?;
        let cur = h["currentIndex"].as_i64().unwrap_or(0);
        if cur <= 0 {
            return Err(refuse("no_history", "there is no previous page"));
        }
        let entry = &h["entries"][(cur - 1) as usize];
        let url = entry["url"].as_str().unwrap_or("");
        if let Some(w) = self.page_refusal(url).await {
            return Err(refuse(
                "url_blocked",
                format!("the previous page is refused ({w})"),
            ));
        }
        let id = entry["id"].as_i64().unwrap_or(0);
        if id == 0 {
            return Err(refuse("no_history", "the previous history entry has no id"));
        }
        self.go(cdp, &tab, json!({}), id).await?;
        let (u, title) = self.guard(cdp, &tab).await?;
        Ok(format!("Went back to {u}\nTitle: {}", clean_text(&title)))
    }

    async fn snapshot(&self, cdp: &Arc<Cdp>, st: &mut State) -> R {
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let v = self
            .script(cdp, &tab, "snapshot", json!({}), js::SNAPSHOT)
            .await?;
        let mut s = format!(
            "Page: {}\nURL: {}\n\n{}",
            clean_text(v["title"].as_str().unwrap_or("")),
            v["url"].as_str().unwrap_or(""),
            clean_text(v["outline"].as_str().unwrap_or(""))
        );
        let om = v["omitted"].as_u64().unwrap_or(0);
        if om > 0 {
            s.push_str("\n[outline truncated: use `read` or scroll for the rest]");
        }
        if v["refs"].as_u64().unwrap_or(0) == 0 {
            s.push_str("\n(no interactive elements)");
        }
        Ok(s)
    }

    async fn read(&self, cdp: &Arc<Cdp>, st: &mut State) -> R {
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let v = self
            .script(cdp, &tab, "read", json!({"max": 20000}), js::READ)
            .await?;
        let total = v["total"].as_u64().unwrap_or(0);
        let mut s = format!(
            "Page: {}\nURL: {}\n\n{}",
            clean_text(v["title"].as_str().unwrap_or("")),
            v["url"].as_str().unwrap_or(""),
            clean_text(v["text"].as_str().unwrap_or(""))
        );
        if total > 20000 {
            s.push_str(&format!("\n[truncated: {total} characters on the page]"));
        }
        Ok(s)
    }

    async fn click(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let (x, y, what) = if let Some(r) = s_arg(input, "ref") {
            let b = self
                .script(cdp, &tab, "refbox", json!({"ref": r}), js::REF_BOX)
                .await?;
            if let Some(e) = b["error"].as_str() {
                return Err(ref_error(e, r));
            }
            (
                b["x"].as_f64().unwrap_or(0.0),
                b["y"].as_f64().unwrap_or(0.0),
                format!("ref {r}"),
            )
        } else if let (Some(x), Some(y)) = (input["x"].as_f64(), input["y"].as_f64()) {
            (x, y, format!("({x:.0}, {y:.0})"))
        } else {
            return Err(refuse(
                "bad_args",
                "click needs a `ref` from the latest snapshot, or `x` and `y`",
            ));
        };
        let clicks = input["clicks"].as_u64().unwrap_or(1).clamp(1, 3);
        let button = match s_arg(input, "button").unwrap_or("left") {
            b @ ("left" | "right" | "middle") => b,
            other => {
                return Err(refuse(
                    "bad_args",
                    format!("unknown button `{other}` (left, right, middle)"),
                ))
            }
        };
        let sid = Some(tab.session_id.as_str());
        let mouse = |kind: &'static str, count: u64| json!({"type": kind, "x": x, "y": y, "button": button, "clickCount": count});
        let call = |p: Value| async move { cdp.call("Input.dispatchMouseEvent", p, sid).await };
        call(json!({"type": "mouseMoved", "x": x, "y": y}))
            .await
            .map_err(|e| refuse("input_failed", e))?;
        // A double or triple click is press/release pairs with a rising click count, as a real
        // mouse sends them (the page sees click, click+dblclick, ...; 3 selects a line).
        for n in 1..=clicks {
            call(mouse("mousePressed", n))
                .await
                .map_err(|e| refuse("input_failed", e))?;
            call(mouse("mouseReleased", n))
                .await
                .map_err(|e| refuse("input_failed", e))?;
        }
        self.settle(cdp, &tab).await?;
        Ok(format!("Clicked {what}{}", dialog_suffix(&tab)))
    }

    /// Refuse when the focused element is a secret field (checked after focusing, so a click
    /// that moved focus cannot smuggle text into a password box).
    async fn check_focus(&self, cdp: &Arc<Cdp>, tab: &Tab) -> R_<Value> {
        let a = self
            .script(cdp, tab, "active", json!({}), js::ACTIVE)
            .await?;
        if a["secret"].as_bool().unwrap_or(false) {
            return Err(refuse(
                "password_field",
                "the focused field looks like a password or one-time code; dev-team never types secrets. Ask the user to enter it themselves",
            ));
        }
        if a["frame"].as_bool().unwrap_or(false) {
            return Err(refuse(
                "focus_in_frame",
                "focus is inside a frame the browser tool cannot inspect",
            ));
        }
        Ok(a)
    }

    async fn type_text(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("bad_args", "type needs `text`"))?;
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        if let Some(r) = s_arg(input, "ref") {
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
        }
        let a = self.check_focus(cdp, &tab).await?;
        if !a["editable"].as_bool().unwrap_or(false) {
            return Err(refuse(
                "not_editable",
                "nothing editable has focus; pass the `ref` of a text field",
            ));
        }
        cdp.call(
            "Input.insertText",
            json!({"text": text}),
            Some(&tab.session_id),
        )
        .await
        .map_err(|e| refuse("input_failed", e))?;
        let mut msg = format!("Typed {} characters", text.chars().count());
        if input["submit"].as_bool().unwrap_or(false) {
            self.key(cdp, &tab, "Enter", false).await?;
            self.settle(cdp, &tab).await?;
            msg.push_str(" and pressed Enter");
            msg.push_str(&dialog_suffix(&tab));
        }
        Ok(msg)
    }

    async fn key(&self, cdp: &Arc<Cdp>, tab: &Tab, key: &str, modified: bool) -> R_<()> {
        let (code, vk, text): (String, i64, Option<&str>) = match key {
            "Enter" => ("Enter".into(), 13, Some("\r")),
            "Tab" => ("Tab".into(), 9, None),
            "Escape" => ("Escape".into(), 27, None),
            "Backspace" => ("Backspace".into(), 8, None),
            "Delete" => ("Delete".into(), 46, None),
            "ArrowUp" => ("ArrowUp".into(), 38, None),
            "ArrowDown" => ("ArrowDown".into(), 40, None),
            "ArrowLeft" => ("ArrowLeft".into(), 37, None),
            "ArrowRight" => ("ArrowRight".into(), 39, None),
            "Home" => ("Home".into(), 36, None),
            "End" => ("End".into(), 35, None),
            "PageUp" => ("PageUp".into(), 33, None),
            "PageDown" => ("PageDown".into(), 34, None),
            "Space" | " " => ("Space".into(), 32, Some(" ")),
            "Insert" => ("Insert".into(), 45, None),
            "ContextMenu" => ("ContextMenu".into(), 93, None),
            k if k.len() <= 3
                && k.starts_with('F')
                && k[1..]
                    .parse::<i64>()
                    .map(|n| (1..=12).contains(&n))
                    .unwrap_or(false) =>
            {
                let n: i64 = k[1..].parse().unwrap_or(1);
                (k.to_string(), 111 + n, None)
            }
            k if k.chars().count() == 1 => {
                let c = k.chars().next().unwrap();
                let vk = c.to_ascii_uppercase() as i64;
                (
                    format!("Key{}", c.to_ascii_uppercase()),
                    vk,
                    (!modified).then_some(k),
                )
            }
            other => return Err(refuse("bad_key", format!("unsupported key `{other}`"))),
        };
        let sid = Some(tab.session_id.as_str());
        let mut down = json!({"type": if text.is_some() {"keyDown"} else {"rawKeyDown"}, "key": key, "code": code, "windowsVirtualKeyCode": vk});
        if let Some(t) = text {
            down["text"] = json!(t);
        }
        cdp.call("Input.dispatchKeyEvent", down, sid)
            .await
            .map_err(|e| refuse("input_failed", e))?;
        cdp.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk}),
            sid,
        )
        .await
        .map_err(|e| refuse("input_failed", e))?;
        Ok(())
    }

    async fn press_key(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let key = s_arg(input, "key").ok_or_else(|| refuse("bad_args", "press_key needs `key`"))?;
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        // `ref`: press on that element (focus it first; a secret field is refused by the check below).
        if let Some(r) = s_arg(input, "ref") {
            let f = self
                .script(
                    cdp,
                    &tab,
                    "focus",
                    json!({"ref": r, "clear": false}),
                    js::FOCUS,
                )
                .await?;
            if let Some(e) = f["error"].as_str() {
                return Err(ref_error(e, r));
            }
        }
        // Typing a single character is typing: it gets the focus check. Navigation keys do too,
        // but only a modified chord (select-all, copy) can leak a secret, so those are refused
        // outright on a secret field.
        let a = self
            .script(cdp, &tab, "active", json!({}), js::ACTIVE)
            .await?;
        let secret = a["secret"].as_bool().unwrap_or(false);
        let is_char = key.chars().count() == 1;
        let modified = input["modifiers"]
            .as_array()
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        if secret && (is_char || modified) {
            return Err(refuse("password_field", "the focused field looks like a password or one-time code; dev-team never types into it or copies from it"));
        }
        if modified {
            return Err(refuse(
                "bad_args",
                "modifier chords are not supported; use `type` and plain keys",
            ));
        }
        self.key(cdp, &tab, key, false).await?;
        self.settle(cdp, &tab).await?;
        Ok(format!("Pressed {key}{}", dialog_suffix(&tab)))
    }

    async fn scroll(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        let tab = self.active(cdp, st).await?;
        self.guard(cdp, &tab).await?;
        let dy = input["dy"].as_f64().unwrap_or(600.0);
        let dx = input["dx"].as_f64().unwrap_or(0.0);
        let v = self
            .script(cdp, &tab, "scroll", json!({"dx": dx, "dy": dy}), js::SCROLL)
            .await?;
        Ok(format!("Scrolled to ({}, {})", v["x"], v["y"]))
    }

    async fn capture(&self, cdp: &Arc<Cdp>, tab: &Tab, params: &Value) -> R_<Vec<u8>> {
        use base64::Engine as _;
        let r = cdp
            .call(
                "Page.captureScreenshot",
                params.clone(),
                Some(&tab.session_id),
            )
            .await
            .map_err(|e| refuse("screenshot_failed", e))?;
        base64::engine::general_purpose::STANDARD
            .decode(r["data"].as_str().unwrap_or(""))
            .map_err(|e| refuse("screenshot_failed", format!("bad image data: {e}")))
    }

    async fn secret_guard(&self, cdp: &Arc<Cdp>, tab: &Tab) -> R_<()> {
        let v = self
            .script(cdp, tab, "secret", json!({}), js::SECRET_CHECK)
            .await?;
        if v["passwordBoxes"].as_u64().unwrap_or(0) > 0 {
            return Err(refuse("secret_field_on_page", "the page has a password field; screenshots are refused so it cannot reach the transcript. Use `snapshot` instead"));
        }
        if v["secretValues"].as_u64().unwrap_or(0) > 0 {
            return Err(refuse(
                "secret_value_on_page",
                "a filled field that looks like a secret is on the page; screenshots are refused",
            ));
        }
        if v["unreadableFrames"].as_u64().unwrap_or(0) > 0 {
            return Err(refuse("unreadable_frame_on_page", "the page embeds a frame the tool cannot inspect for secrets; screenshots are refused. Use `snapshot` instead"));
        }
        Ok(())
    }

    async fn tabs(&self, cdp: &Arc<Cdp>, st: &mut State, input: &Value) -> R {
        match s_arg(input, "action").unwrap_or("list") {
            "list" => {
                let mut rows = Vec::new();
                for (i, t) in st.tabs.clone().iter().enumerate() {
                    let info = cdp
                        .call(
                            "Target.getTargetInfo",
                            json!({"targetId": t.target_id}),
                            None,
                        )
                        .await
                        .map(|r| r["targetInfo"].clone())
                        .unwrap_or(Value::Null);
                    rows.push(json!({
                        "index": i,
                        "active": i == st.active,
                        "url": clean_text(info["url"].as_str().unwrap_or("")),
                        "title": clean_text(info["title"].as_str().unwrap_or("")),
                    }));
                }
                Ok(serde_json::to_string_pretty(&rows).unwrap_or_default())
            }
            "new" => {
                // Gate the address before any tab is created, so a refused URL is never requested.
                let url = s_arg(input, "url");
                if let Some(u) = url {
                    if let Some(w) = self.page_refusal(u).await {
                        return Err(refuse("url_blocked", w));
                    }
                }
                let i = self.new_tab(cdp, st).await?;
                if let Some(u) = url {
                    let tab = st.tabs[i].clone();
                    self.go(cdp, &tab, json!({"url": u}), 0).await?;
                    self.guard(cdp, &tab).await?;
                }
                Ok(format!("Opened tab {i}"))
            }
            "switch" => {
                let i = input["index"]
                    .as_u64()
                    .ok_or_else(|| refuse("bad_args", "switch needs `index`"))?
                    as usize;
                if i >= st.tabs.len() {
                    return Err(refuse("bad_tab", format!("no tab {i}")));
                }
                st.active = i;
                cdp.call(
                    "Target.activateTarget",
                    json!({"targetId": st.tabs[i].target_id}),
                    None,
                )
                .await
                .map_err(|e| refuse("tab_failed", e))?;
                Ok(format!("Switched to tab {i}"))
            }
            "close" => {
                let i = input["index"]
                    .as_u64()
                    .map(|v| v as usize)
                    .unwrap_or(st.active);
                if i >= st.tabs.len() {
                    return Err(refuse("bad_tab", format!("no tab {i}")));
                }
                let t = st.tabs.remove(i);
                st.active = active_after_close(st.active, i, st.tabs.len());
                cdp.call("Target.closeTarget", json!({"targetId": t.target_id}), None)
                    .await
                    .map_err(|e| refuse("tab_failed", e))?;
                Ok(format!("Closed tab {i}"))
            }
            other => Err(refuse(
                "bad_args",
                format!("unknown tabs action `{other}` (list, new, switch, close)"),
            )),
        }
    }
}

async fn url_refusal(settings: &Settings, url: &str) -> Option<String> {
    let origins = settings.origins();
    if let Some(w) = urlgate::refusal(url, &origins) {
        return Some(w);
    }
    if settings.resolve_dns && !urlgate::is_blank(url) {
        if let urlgate::Verdict::Allow { dns_name: Some(n) } = urlgate::judge(url, &origins) {
            if let Err(w) = urlgate::vet_name(&n).await {
                return Some(w);
            }
        }
    }
    None
}

/// Appended to an op's answer when the op left a JavaScript dialog open.
fn dialog_suffix(tab: &Tab) -> String {
    match dialog_of(tab) {
        Some(d) => format!(
            "\nA {} dialog opened (\"{}\"): call `dialog` to accept or dismiss it",
            changes::clean(d["type"].as_str().unwrap_or("alert"), 30),
            changes::clean(d["message"].as_str().unwrap_or(""), 120)
        ),
        None => String::new(),
    }
}

/// Keep a tab's dialog state and console lines current from its CDP events.
fn spawn_tab_listener(cdp: &Arc<Cdp>, tab: &Tab) {
    let mut rx = cdp.subscribe();
    let (sid, dialog, console) = (
        tab.session_id.clone(),
        tab.dialog.clone(),
        tab.console.clone(),
    );
    tokio::spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            };
            if ev.session_id.as_deref() != Some(sid.as_str()) {
                continue;
            }
            let push = |line: String| {
                if let Ok(mut c) = console.lock() {
                    if c.len() >= CONSOLE_KEEP {
                        c.pop_front();
                    }
                    c.push_back(line);
                }
            };
            match ev.method.as_str() {
                "Page.javascriptDialogOpening" => {
                    if let Ok(mut d) = dialog.lock() {
                        *d = Some(json!({
                            "type": ev.params["type"].as_str().unwrap_or("alert"),
                            "message": ev.params["message"].as_str().unwrap_or(""),
                        }));
                    }
                }
                "Page.javascriptDialogClosed" => {
                    if let Ok(mut d) = dialog.lock() {
                        *d = None;
                    }
                }
                "Runtime.consoleAPICalled" => {
                    let kind = ev.params["type"].as_str().unwrap_or("log");
                    let text: Vec<String> = ev.params["args"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .map(|x| {
                                    x["value"]
                                        .as_str()
                                        .map(String::from)
                                        .or_else(|| x["value"].as_f64().map(|n| n.to_string()))
                                        .or_else(|| x["value"].as_bool().map(|b| b.to_string()))
                                        .or_else(|| x["description"].as_str().map(String::from))
                                        .unwrap_or_default()
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    push(format!("[{kind}] {}", text.join(" ")));
                }
                "Runtime.exceptionThrown" => {
                    let d = &ev.params["exceptionDetails"];
                    let m = d["exception"]["description"]
                        .as_str()
                        .or(d["text"].as_str())
                        .unwrap_or("exception");
                    push(format!("[exception] {m}"));
                }
                _ => {}
            }
        }
    });
}

/// Index of the active tab after tab `closed` was removed (`len` tabs remain).
fn active_after_close(active: usize, closed: usize, len: usize) -> usize {
    let a = if closed < active { active - 1 } else { active };
    a.min(len.saturating_sub(1))
}

type R_<T> = std::result::Result<T, String>;

fn ref_error(code: &str, r: &str) -> String {
    match code {
        "stale_ref" => refuse("stale_ref", format!("`{r}` is not on the page any more; take a new snapshot")),
        "not_visible" => refuse("not_visible", format!("`{r}` has no size on the page")),
        "password_field" => refuse(
            "password_field",
            "that field looks like a password or one-time code; dev-team never types secrets. Ask the user to enter it themselves",
        ),
        other => refuse(other, format!("could not use `{r}`")),
    }
}

/// Scheme and host only: a refused URL's path and query may carry tokens.
fn host_only(url: &str) -> String {
    url::Url::parse(url)
        .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("?")))
        .unwrap_or_else(|_| "an unparsable URL".into())
}

fn png_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 24 || &b[1..4] != b"PNG" {
        return None;
    }
    Some((
        u32::from_be_bytes([b[16], b[17], b[18], b[19]]),
        u32::from_be_bytes([b[20], b[21], b[22], b[23]]),
    ))
}

fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(data)
}

#[cfg(test)]
mod close_tests {
    use super::active_after_close;

    #[test]
    fn closing_an_earlier_tab_keeps_the_same_active_page() {
        // [A,B,C] with B active; close A -> [B,C], active must be 0 (still B).
        assert_eq!(active_after_close(1, 0, 2), 0);
        // closing a later tab leaves active alone; closing the active last tab clamps.
        assert_eq!(active_after_close(0, 2, 2), 0);
        assert_eq!(active_after_close(2, 2, 2), 1);
        assert_eq!(active_after_close(0, 0, 0), 0);
    }
}
