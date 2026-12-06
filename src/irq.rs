//! Agent interrupt controller: cheap polling, expensive wakes.
//!
//! A model turn is the expensive execution context; polling with it ("anything new?" "no") is the
//! wasteful arrangement. A [`Probe`] is the cheap device controller: it observes an external subject
//! each tick and the kernel here decides whether the tick deserves a model turn. Port of KiroCrew's
//! `irq.py` with the OS vocabulary kept: masking (time-bounded dedupe), coalescing (several anomalies
//! folded into one wake), NMI ([`Severity::Immediate`]), epoch reset, stuck-IRQ backstop (consecutive
//! errors) and [`Severity::Terminal`] (the watch ends).
//!
//! One kernel, one entry point: [`run`] runs ONE tick and returns a [`Verdict`] (Quiet / Wake /
//! Terminal / Fallback). The Python `Skip`/`Report`/`Done` exceptions become the verdict's outcome;
//! [`poll`] adds the panic guard and the system clock/state directory. Anything unexpected resolves
//! to `Fallback` ("keep the schedule you had") because a redundant cycle costs tokens while a lost
//! wake costs the task.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// A fired alert re-arms after this long while its condition persists (delivery is unobservable, so
/// dedupe is a bounded delay and never a permanent acknowledgement).
pub const DEFAULT_REALERT_SECS: f64 = 6.0 * 3600.0;
/// Consecutive failed observations before the kernel reports the watch is blind.
pub const DEFAULT_MAX_CONSECUTIVE_ERRORS: u32 = 6;
/// Shortest a coalescing window stays open (a floor, not a timeout).
pub const DEFAULT_COALESCE_SECS: f64 = 240.0;
/// Hard wall-clock bound on a window, measured from the oldest entry still in it.
pub const DEFAULT_COALESCE_MAX_SECS: f64 = 1800.0;
const MAX_LIST: usize = 8;

/// Persisted-key sentinels: `=` for [`ResetsOn::Revision`] keys, `~` for [`ResetsOn::Never`] keys.
const EPOCH_SENTINEL: char = '=';
const STICKY_SENTINEL: char = '~';
const BLIND_KEY: &str = "blind";

const PERSIST_WARNING: &str = "WARNING: the watch's state directory is unwritable, so alert \
deduplication is degraded (repeats possible). Fix permissions on the watch directory under the data home.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// An anomaly: masked and folded into a coalesced wake.
    Wake,
    /// The subject reached an end state: deliver and end the watch.
    Terminal,
    /// Bypasses the coalescing delay (not the mask): waiting would observe nothing further.
    Immediate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetsOn {
    /// A new revision of the subject clears it (check-rollup shape).
    Revision,
    /// Belongs to the subject, not the revision (a comment): survives an epoch change.
    Never,
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub key: String,
    pub severity: Severity,
    pub brief: String,
    pub resets_on: ResetsOn,
}

impl Observation {
    pub fn new(key: impl Into<String>, severity: Severity, brief: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            severity,
            brief: brief.into(),
            resets_on: ResetsOn::Revision,
        }
    }
    pub fn never(mut self) -> Self {
        self.resets_on = ResetsOn::Never;
        self
    }
    fn dedupe_key(&self) -> String {
        let s = match self.resets_on {
            ResetsOn::Revision => EPOCH_SENTINEL,
            ResetsOn::Never => STICKY_SENTINEL,
        };
        format!("{s}{}", self.key)
    }
}

/// A probe's complete report for one tick.
#[derive(Debug, Clone)]
pub struct Tick {
    /// Identity token of the subject as observed now (e.g. a PR head). Empty disables epoch resets.
    pub epoch: String,
    pub observations: Vec<Observation>,
    /// Sub-observations not yet settled (drives the window's convergence close).
    pub pending: u32,
    /// False when the probe could not observe the subject at all.
    pub fetch_ok: bool,
    pub detail: String,
}

impl Default for Tick {
    fn default() -> Self {
        Self {
            epoch: String::new(),
            observations: vec![],
            pending: 0,
            fetch_ok: true,
            detail: String::new(),
        }
    }
}

impl Tick {
    pub fn blind(detail: impl Into<String>) -> Self {
        Self {
            fetch_ok: false,
            detail: detail.into(),
            ..Default::default()
        }
    }
}

/// What the kernel reads off a driver: a stable watch identity (cron job id / monitor id) and the
/// probe's configuration message.
#[derive(Debug, Clone, Default)]
pub struct Ctx {
    pub identity: String,
    pub message: String,
    /// True for the in-process driver. A probe whose script driver is retired refuses otherwise.
    pub in_process: bool,
}

/// A configuration that can never become valid ends the watch (Python `ValueError` -> `Done`);
/// `Refused` is a driver the probe will not serve (Python `RuntimeError`): it surfaces as `Fallback`
/// so the caller keeps its schedule and the evidence rather than deleting the watch.
#[derive(Debug)]
pub enum IdentityError {
    Invalid(String),
    Refused(String),
}

pub trait Probe {
    /// `(subject_kind, subject_id)`, called once per tick.
    fn identity(&mut self, ctx: &Ctx) -> Result<(String, String), IdentityError>;
    /// ONE bounded observation. Expected failures return `Tick::blind`.
    fn observe(&mut self, ctx: &Ctx) -> Tick;
    /// Optional overrides for the kernel's bounds. Only `coalesce_secs` is honoured.
    fn tuning(&self) -> HashMap<String, f64> {
        HashMap::new()
    }
    /// Text appended ONCE to a delivered wake, after every brief.
    fn wake_suffix(&self) -> String {
        String::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to service; the driver must not spend a model turn.
    Quiet,
    /// Service now; `body` is the wake text.
    Wake,
    /// The subject is finished; stop watching it.
    Terminal,
    /// The kernel reached no verdict (or the subject was not observed): keep the driver's schedule.
    Fallback,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub outcome: Outcome,
    /// Wake/terminal text; a log-only reason otherwise.
    pub body: String,
    /// Terminal only: the probe's own end keys (empty = "ended, not necessarily well").
    pub keys: Vec<String>,
    /// Fallback only: the subject was not observed at all (as opposed to a kernel/probe defect).
    pub blind: bool,
}

impl Verdict {
    fn new(outcome: Outcome, body: impl Into<String>) -> Self {
        Self {
            outcome,
            body: body.into(),
            keys: vec![],
            blind: false,
        }
    }
    fn quiet(body: impl Into<String>) -> Self {
        Self::new(Outcome::Quiet, body)
    }
    fn wake(body: impl Into<String>) -> Self {
        Self::new(Outcome::Wake, body)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub realert_secs: f64,
    pub max_consecutive_errors: u32,
    pub coalesce_secs: f64,
    pub coalesce_max_secs: f64,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            realert_secs: DEFAULT_REALERT_SECS,
            max_consecutive_errors: DEFAULT_MAX_CONSECUTIVE_ERRORS,
            coalesce_secs: DEFAULT_COALESCE_SECS,
            coalesce_max_secs: DEFAULT_COALESCE_MAX_SECS,
        }
    }
}

/// Where watch state lives and what time it is. Tests pass a temp dir and a fixed clock.
#[derive(Debug, Clone)]
pub struct Env {
    pub dir: PathBuf,
    pub now: f64,
}

impl Env {
    pub fn system() -> Self {
        Self {
            dir: crate::paths::home().join("watch"),
            now: now_secs(),
        }
    }
}

pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Fold externally-authored text for use in state keys and wake briefs: anything outside a small safe
/// set becomes `_`, capped at 120 chars.
pub fn sanitize_label(value: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[^\w .,:()\[\]/+#\-]").unwrap());
    re.replace_all(value, "_").chars().take(120).collect()
}

fn fold(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect()
}

/// Per-WATCH state file. The digest covers the exact (unfolded) subject and the watch identity, so two
/// watches on one subject keep independent memories and fold-equivalent subjects cannot collide.
pub fn state_path(dir: &Path, subject_kind: &str, subject_id: &str, job_id: &str) -> PathBuf {
    let mut kind = fold(subject_kind, 40);
    if kind.is_empty() {
        kind = "watch".into();
    }
    let fold_id = fold(subject_id, 60);
    let digest = hex::encode(Sha256::digest(
        format!("{subject_kind}#{subject_id}#{job_id}").as_bytes(),
    ));
    dir.join(kind)
        .join(format!("{fold_id}-{}.json", &digest[..10]))
}

// ---------------------------------------------------------------------------------------------
// persisted state

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    pub brief: String,
    pub opened_at: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub epoch: Option<String>,
    pub alerted: BTreeMap<String, f64>,
    pub errors: u32,
    pub coalescing: BTreeMap<String, Row>,
}

impl State {
    fn is_empty(&self) -> bool {
        *self == State::default()
    }
    fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        if let Some(e) = &self.epoch {
            m.insert("epoch".into(), json!(e));
        }
        m.insert("alerted".into(), json!(self.alerted));
        if self.errors > 0 {
            m.insert("errors".into(), json!(self.errors));
        }
        if !self.coalescing.is_empty() {
            let rows: BTreeMap<&String, Value> = self
                .coalescing
                .iter()
                .map(|(k, r)| {
                    let mut o = serde_json::Map::new();
                    o.insert("brief".into(), json!(r.brief));
                    if let Some(t) = r.opened_at {
                        o.insert("opened_at".into(), json!(t));
                    }
                    (k, Value::Object(o))
                })
                .collect();
            m.insert("coalescing".into(), json!(rows));
        }
        Value::Object(m)
    }
    fn serialized(&self) -> String {
        self.to_json().to_string()
    }
}

fn coerce_ts(v: Option<&Value>) -> Option<f64> {
    let n = v?.as_f64()?;
    n.is_finite().then_some(n)
}

/// A bare probe key written before the sentinels existed is adopted into the epoch space.
fn migrate_key(key: &str) -> String {
    if key == BLIND_KEY || key.starts_with(EPOCH_SENTINEL) || key.starts_with(STICKY_SENTINEL) {
        key.to_string()
    } else {
        format!("{EPOCH_SENTINEL}{key}")
    }
}

/// Read state, coercing every field to its expected type. Malformed or unusable persisted data
/// degrades to fresh state (one duplicate wake), never a crash loop.
pub fn load_state(path: &Path) -> State {
    let Ok(text) = std::fs::read_to_string(path) else {
        return State::default();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return State::default();
    };
    let Some(obj) = data.as_object() else {
        return State::default();
    };
    let mut st = State::default();
    if let Some(e) = obj.get("epoch").and_then(Value::as_str) {
        st.epoch = Some(e.to_string());
    }
    if let Some(a) = obj.get("alerted").and_then(Value::as_object) {
        for (k, raw) in a {
            if let Some(ts) = coerce_ts(Some(raw)) {
                st.alerted.insert(migrate_key(k), ts);
            }
        }
    }
    if let Some(n) = obj.get("errors").and_then(Value::as_u64) {
        st.errors = n.min(u32::MAX as u64) as u32;
    }
    // Read, never stored: seeds legacy window rows with the age they were persisted with.
    let started = coerce_ts(obj.get("coalesce_started_at"));
    if let Some(rows) = obj.get("coalescing").and_then(Value::as_object) {
        for (k, row) in rows {
            let (brief, opened) = match row {
                Value::String(s) => (s.clone(), started),
                Value::Object(o) => match o.get("brief").and_then(Value::as_str) {
                    Some(b) => (b.to_string(), coerce_ts(o.get("opened_at"))),
                    None => continue,
                },
                _ => continue,
            };
            st.coalescing.insert(
                migrate_key(k),
                Row {
                    brief,
                    opened_at: opened,
                },
            );
        }
    }
    st
}

/// Persist state atomically (owner-only). Returns false when the write failed.
pub fn save_state(path: &Path, st: &State) -> bool {
    crate::store::atomic_write(path, st.serialized().as_bytes()).is_ok()
}

fn usable_bound(name: &str, raw: f64, default: f64) -> f64 {
    if raw.is_finite() && raw >= 0.0 {
        raw
    } else {
        tracing::warn!("irq: {name} is not a usable bound ({raw}); using {default}");
        default
    }
}

fn coalesced_brief(briefs: &[String]) -> String {
    let mut shown: Vec<String> = briefs.iter().take(MAX_LIST).cloned().collect();
    if briefs.len() > shown.len() {
        shown.push(format!("(+{} more)", briefs.len() - shown.len()));
    }
    shown.join("\n\n")
}

/// Run ONE tick of `probe` and return the kernel's verdict.
///
/// Coalescing: a window opens on the first non-immediate anomaly and every entry carries its own open
/// time. An entry TRIGGERS a wake when `age >= coalesce_secs && (pending == 0 || entry is Never)`; the
/// wake then carries every entry the same population gate admits. When the oldest entry passes
/// `coalesce_max_secs` the whole window flushes. `coalesce_secs == 0` restores fire-on-first-anomaly.
#[allow(unused_assignments)] // persist_ok is written by the persist macros on exits that never read it
pub fn run(env: &Env, ctx: &Ctx, probe: &mut dyn Probe, bounds: Bounds) -> Verdict {
    let (subject_kind, subject_id) = match probe.identity(ctx) {
        Ok(x) => x,
        Err(IdentityError::Invalid(m)) => {
            return Verdict::new(Outcome::Terminal, format!("watch: {m}; removing the watch"));
        }
        Err(IdentityError::Refused(m)) => {
            let mut v = Verdict::new(Outcome::Fallback, m);
            v.blind = false;
            return v;
        }
    };
    let d = Bounds::default();
    let mut coalesce_secs = bounds.coalesce_secs;
    if let Some(v) = probe.tuning().get("coalesce_secs") {
        coalesce_secs = *v;
    }
    let coalesce_secs = usable_bound("coalesce_secs", coalesce_secs, d.coalesce_secs);
    let coalesce_max_secs = usable_bound(
        "coalesce_max_secs",
        bounds.coalesce_max_secs,
        d.coalesce_max_secs,
    );
    let realert_secs = usable_bound("realert_secs", bounds.realert_secs, d.realert_secs);
    let max_errors = bounds.max_consecutive_errors;
    let suffix = probe.wake_suffix();

    let body = |briefs: &[String]| -> String {
        let joined = coalesced_brief(briefs);
        if suffix.is_empty() {
            joined
        } else if joined.is_empty() {
            suffix.clone()
        } else {
            format!("{joined}\n\n{suffix}")
        }
    };

    let path = state_path(&env.dir, &subject_kind, &subject_id, &ctx.identity);
    let mut state = load_state(&path);
    let subject = format!("{subject_kind} {subject_id}");
    let loaded = (!state.is_empty()).then(|| state.serialized());
    let mut persist_ok = true;
    let now = env.now;

    macro_rules! persist {
        () => {
            if !save_state(&path, &state) {
                persist_ok = false;
            }
        };
    }
    macro_rules! persist_if_changed {
        () => {
            if loaded.as_deref() != Some(state.serialized().as_str()) {
                persist!();
            }
        };
    }
    macro_rules! with_warning {
        ($b:expr) => {{
            let b: String = $b;
            if persist_ok {
                b
            } else {
                format!("{b}\n\n{PERSIST_WARNING}")
            }
        }};
    }

    let tick = probe.observe(ctx);

    if !tick.fetch_ok {
        state.errors += 1;
        let errors = state.errors;
        persist!();
        if !persist_ok {
            // The streak cannot be remembered, so the counted threshold is unreachable: say it on
            // every such tick (repeats are the correct degradation).
            return Verdict::wake(format!(
                "Watch on {subject}: the probe is failing AND the watch's state directory is unwritable ({}), \
                 so the failure streak cannot be tracked. The watch is inoperative until both are fixed; \
                 expect this alert to repeat.",
                path.parent().map(|p| p.display().to_string()).unwrap_or_default()
            ));
        }
        if errors >= max_errors {
            // `>=` with the same time-bounded re-arm as every alert: equality would turn one lost
            // delivery into permanent silence.
            let blind_ts = state.alerted.get(BLIND_KEY).copied();
            // 0 <= elapsed: a future timestamp reads as stale, not as suppression forever.
            let fresh = blind_ts.is_some_and(|t| (0.0..realert_secs).contains(&(now - t)));
            if !fresh {
                state.alerted.insert(BLIND_KEY.into(), now);
                persist!();
                return Verdict::wake(format!(
                    "Watch on {subject}: the probe has failed {errors} consecutive ticks (credentials \
                     expired? network?). The watch is blind until this is fixed; it will re-alert every \
                     few hours while the failure persists."
                ));
            }
            let mut v = Verdict::new(
                Outcome::Fallback,
                format!("probe failed ({errors} consecutive; blind alert deduped)"),
            );
            v.blind = true;
            return v;
        }
        // BLIND, not unchanged: a failed fetch means the subject was not observed at all.
        let mut v = Verdict::new(
            Outcome::Fallback,
            format!("probe failed ({errors} consecutive)"),
        );
        v.blind = true;
        return v;
    }

    if state.errors > 0 {
        state.errors = 0;
        // A recovered streak clears the blind marker so the NEXT streak alerts promptly.
        state.alerted.remove(BLIND_KEY);
    }

    let epoch_changed =
        !tick.epoch.is_empty() && state.epoch.as_deref() != Some(tick.epoch.as_str());
    if epoch_changed {
        // Fresh epoch, fresh memory, except sticky (Never) entries in BOTH `alerted` and the open
        // window: a comment has not stopped being true because the head moved, and an undelivered
        // window entry the probe no longer reports would otherwise be destroyed. `blind` is not
        // carried over.
        let carried: BTreeMap<String, f64> = state
            .alerted
            .iter()
            .filter(|(k, _)| k.starts_with(STICKY_SENTINEL))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let carried_window: BTreeMap<String, Row> = state
            .coalescing
            .iter()
            .filter(|(k, _)| k.starts_with(STICKY_SENTINEL))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        state = State {
            epoch: Some(tick.epoch.clone()),
            alerted: carried,
            errors: 0,
            coalescing: carried_window,
        };
    }

    // Sticky keys have no epoch bound, so drop the ones already past the re-alert window: they no
    // longer suppress anything.
    state
        .alerted
        .retain(|k, ts| !(k.starts_with(STICKY_SENTINEL) && now - *ts >= realert_secs));

    let should_alert = |alerted: &BTreeMap<String, f64>, key: &str| -> bool {
        match alerted.get(key) {
            Some(ts) => !(0.0..realert_secs).contains(&(now - ts)),
            None => true,
        }
    };

    let terminal: Vec<&Observation> = tick
        .observations
        .iter()
        .filter(|o| o.severity == Severity::Terminal)
        .collect();
    if !terminal.is_empty() {
        persist!();
        let briefs: Vec<String> = terminal
            .iter()
            .filter(|o| !o.brief.is_empty())
            .map(|o| o.brief.clone())
            .collect();
        let mut v = Verdict::new(Outcome::Terminal, with_warning!(body(&briefs)));
        v.keys = terminal.iter().map(|o| o.key.clone()).collect();
        return v;
    }

    for obs in &tick.observations {
        if obs.severity == Severity::Immediate && should_alert(&state.alerted, &obs.dedupe_key()) {
            state.alerted.insert(obs.dedupe_key(), now);
            persist!();
            return Verdict::wake(with_warning!(body(std::slice::from_ref(&obs.brief))));
        }
    }

    let mut fresh_wakes: BTreeMap<String, String> = BTreeMap::new();
    for o in &tick.observations {
        if o.severity == Severity::Wake && should_alert(&state.alerted, &o.dedupe_key()) {
            fresh_wakes.insert(o.dedupe_key(), o.brief.clone());
        }
    }

    if coalesce_secs <= 0.0 {
        if !fresh_wakes.is_empty() {
            for k in fresh_wakes.keys() {
                state.alerted.insert(k.clone(), now);
            }
            persist!();
            let briefs: Vec<String> = fresh_wakes.values().cloned().collect();
            return Verdict::wake(with_warning!(body(&briefs)));
        }
        persist_if_changed!();
        return Verdict::quiet(if tick.detail.is_empty() {
            format!("{} pending", tick.pending)
        } else {
            tick.detail.clone()
        });
    }

    // Prune before extending: an anomaly that CLEARED while the window was open must not be reported.
    // Sticky entries are exempt: "the probe stopped reporting it" means it stopped LOOKING (a comment
    // aged out of its horizon), not that it cleared.
    let observed: std::collections::HashSet<String> = tick
        .observations
        .iter()
        .filter(|o| o.severity == Severity::Wake)
        .map(|o| o.dedupe_key())
        .collect();
    let mut window: BTreeMap<String, Row> = state
        .coalescing
        .iter()
        .filter(|(k, _)| observed.contains(*k) || k.starts_with(STICKY_SENTINEL))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // A fresh signal joins with its OWN open time; re-observing refreshes the brief, never the stamp.
    for (k, brief) in &fresh_wakes {
        match window.get_mut(k) {
            Some(row) => row.brief = brief.clone(),
            None => {
                window.insert(
                    k.clone(),
                    Row {
                        brief: brief.clone(),
                        opened_at: Some(now),
                    },
                );
            }
        }
    }
    if window.is_empty() {
        state.coalescing.clear();
        persist_if_changed!();
        return Verdict::quiet(if tick.detail.is_empty() {
            format!("{} pending", tick.pending)
        } else {
            tick.detail.clone()
        });
    }
    // A row with no usable stamp (or one in the future: clock rollback) opens its clock now.
    for row in window.values_mut() {
        match row.opened_at {
            Some(t) if t.is_finite() && t <= now => {}
            _ => row.opened_at = Some(now),
        }
    }
    state.coalescing = window.clone();
    // Persist BEFORE evaluating the fire condition so `persist_ok` reflects this tick's write.
    persist!();

    let converged = tick.pending == 0;
    let ages: BTreeMap<&String, f64> = window
        .iter()
        .map(|(k, r)| (k, now - r.opened_at.unwrap_or(now)))
        .collect();
    let oldest = ages.values().cloned().fold(0.0, f64::max);
    let is_new_rev =
        |k: &str, age: f64| epoch_changed && !k.starts_with(STICKY_SENTINEL) && age < coalesce_secs;

    let mut fire: BTreeMap<String, String> = BTreeMap::new();
    if oldest >= coalesce_max_secs {
        // The hard cap is window-level and absolute, not gated behind the floor.
        for (k, row) in &window {
            if !is_new_rev(k, ages[k]) {
                fire.insert(k.clone(), row.brief.clone());
            }
        }
    } else {
        let mut triggered = false;
        for (k, row) in &window {
            if !(converged || k.starts_with(STICKY_SENTINEL)) {
                continue;
            }
            // A brand-new head observation must not ride a carried sticky entry's wake before it
            // serves its own floor.
            if is_new_rev(k, ages[k]) {
                continue;
            }
            fire.insert(k.clone(), row.brief.clone());
            if ages[k] >= coalesce_secs {
                triggered = true;
            }
        }
        if !triggered {
            fire.clear();
        }
    }

    // `persist_ok` gates the partial fire: withholding is only a DELAY while the window can be
    // remembered; with an unwritable directory it would be a LOSS, so fall through and deliver all.
    if !fire.is_empty() && persist_ok {
        for k in fire.keys() {
            state.alerted.insert(k.clone(), now);
        }
        // The remainder keeps its OWN stamps, so a partial fire never pushes it out.
        state.coalescing = window
            .iter()
            .filter(|(k, _)| !fire.contains_key(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        persist!();
        let briefs: Vec<String> = fire.values().cloned().collect();
        return Verdict::wake(with_warning!(body(&briefs)));
    }

    if !persist_ok {
        let briefs: Vec<String> = window.values().map(|r| r.brief.clone()).collect();
        return Verdict::wake(with_warning!(body(&briefs)));
    }

    Verdict::quiet(format!(
        "coalescing window open {}s/{}s, {} anomaly(ies) coalescing, {} pending",
        oldest as i64,
        coalesce_secs as i64,
        window.len(),
        tick.pending
    ))
}

/// Run ONE tick on the system clock and state directory, with a panic guard: a probe or kernel defect
/// resolves to `Fallback`, never to silence. `identity` must be stable for the life of the watch.
pub fn poll(identity: &str, message: &str, probe: &mut dyn Probe) -> Verdict {
    poll_with(&Env::system(), identity, message, probe)
}

pub fn poll_with(env: &Env, identity: &str, message: &str, probe: &mut dyn Probe) -> Verdict {
    let ctx = Ctx {
        identity: identity.to_string(),
        message: message.to_string(),
        in_process: true,
    };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(env, &ctx, probe, Bounds::default())
    }));
    match res {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!(
                "irq: poll({identity}) panicked; falling back to the driver's own schedule"
            );
            Verdict::new(Outcome::Fallback, "probe raised")
        }
    }
}

// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        tick: Tick,
        kind: &'static str,
        id: &'static str,
        invalid: bool,
        panics: bool,
        suffix: String,
        tune: Option<f64>,
        identity_calls: u32,
    }
    impl Fake {
        fn new(tick: Tick) -> Self {
            Fake {
                tick,
                kind: "gh-pr",
                id: "o/r#1",
                invalid: false,
                panics: false,
                suffix: String::new(),
                tune: None,
                identity_calls: 0,
            }
        }
    }
    impl Probe for Fake {
        fn identity(&mut self, _c: &Ctx) -> Result<(String, String), IdentityError> {
            self.identity_calls += 1;
            if self.invalid {
                return Err(IdentityError::Invalid("bad message".into()));
            }
            Ok((self.kind.into(), self.id.into()))
        }
        fn observe(&mut self, _c: &Ctx) -> Tick {
            if self.panics {
                panic!("probe bug");
            }
            self.tick.clone()
        }
        fn tuning(&self) -> HashMap<String, f64> {
            let mut m = HashMap::new();
            if let Some(t) = self.tune {
                m.insert("coalesce_secs".to_string(), t);
            }
            m
        }
        fn wake_suffix(&self) -> String {
            self.suffix.clone()
        }
    }

    fn env(d: &tempfile::TempDir, now: f64) -> Env {
        Env {
            dir: d.path().to_path_buf(),
            now,
        }
    }
    fn ctx(id: &str) -> Ctx {
        Ctx {
            identity: id.into(),
            message: String::new(),
            in_process: true,
        }
    }
    fn obs(key: &str, sev: Severity) -> Observation {
        Observation::new(key, sev, format!("brief {key}"))
    }
    fn tick(epoch: &str, o: Vec<Observation>, pending: u32) -> Tick {
        Tick {
            epoch: epoch.into(),
            observations: o,
            pending,
            fetch_ok: true,
            detail: String::new(),
        }
    }
    fn tiny(coalesce: f64) -> Bounds {
        Bounds {
            coalesce_secs: coalesce,
            ..Default::default()
        }
    }

    #[test]
    fn identity_invalid_becomes_terminal_and_called_once() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(Tick::default());
        p.invalid = true;
        let v = run(&env(&d, 1000.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Terminal);
        assert!(v.body.contains("removing the watch"));
        let mut q = Fake::new(Tick::default());
        run(&env(&d, 1000.0), &ctx("j"), &mut q, Bounds::default());
        assert_eq!(q.identity_calls, 1);
    }

    #[test]
    fn identity_refused_is_fallback_not_terminal() {
        struct R;
        impl Probe for R {
            fn identity(&mut self, _: &Ctx) -> Result<(String, String), IdentityError> {
                Err(IdentityError::Refused("retired driver".into()))
            }
            fn observe(&mut self, _: &Ctx) -> Tick {
                unreachable!()
            }
        }
        let d = tempfile::tempdir().unwrap();
        let v = run(&env(&d, 1.0), &ctx("j"), &mut R, Bounds::default());
        assert_eq!(v.outcome, Outcome::Fallback);
    }

    #[test]
    fn terminal_wins_over_an_open_window_and_carries_keys() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick(
            "h1",
            vec![
                obs("red", Severity::Wake),
                obs("merged", Severity::Terminal),
            ],
            3,
        ));
        let v = run(&env(&d, 10.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Terminal);
        assert_eq!(v.keys, vec!["merged".to_string()]);
    }

    #[test]
    fn immediate_bypasses_the_window_but_not_the_mask() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("conflict", Severity::Immediate)], 5));
        let v = run(&env(&d, 100.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Wake);
        // Same condition next tick: masked.
        let v = run(&env(&d, 160.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Quiet);
        // After the re-alert window it re-arms.
        let v = run(
            &env(&d, 100.0 + DEFAULT_REALERT_SECS + 1.0),
            &ctx("j"),
            &mut p,
            Bounds::default(),
        );
        assert_eq!(v.outcome, Outcome::Wake);
    }

    #[test]
    fn future_timestamp_reads_as_stale_not_forever_suppression() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("c", Severity::Immediate)], 0));
        assert_eq!(
            run(&env(&d, 5000.0), &ctx("j"), &mut p, Bounds::default()).outcome,
            Outcome::Wake
        );
        // Clock rolled back: alert timestamp is in the future.
        assert_eq!(
            run(&env(&d, 100.0), &ctx("j"), &mut p, Bounds::default()).outcome,
            Outcome::Wake
        );
    }

    #[test]
    fn floor_blocks_premature_converged_wake_then_fires() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("red", Severity::Wake)], 0));
        let b = tiny(100.0);
        assert_eq!(
            run(&env(&d, 1000.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        assert_eq!(
            run(&env(&d, 1050.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        let v = run(&env(&d, 1100.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief red"));
    }

    #[test]
    fn hard_cap_fires_when_pending_never_drains_and_flushes_whole_window() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 4));
        let b = Bounds {
            coalesce_secs: 10.0,
            coalesce_max_secs: 200.0,
            ..Default::default()
        };
        assert_eq!(
            run(&env(&d, 0.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        p.tick.observations.push(obs("b", Severity::Wake));
        assert_eq!(
            run(&env(&d, 150.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        let v = run(&env(&d, 200.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief a") && v.body.contains("brief b"));
    }

    #[test]
    fn hard_cap_outranks_a_floor_set_above_it() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 4));
        let b = Bounds {
            coalesce_secs: 5000.0,
            coalesce_max_secs: 100.0,
            ..Default::default()
        };
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        assert_eq!(
            run(&env(&d, 100.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Wake
        );
    }

    #[test]
    fn staggered_reds_fold_into_one_wake() {
        let d = tempfile::tempdir().unwrap();
        let b = tiny(100.0);
        let mut p = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 3));
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        p.tick.observations.push(obs("b", Severity::Wake));
        assert_eq!(
            run(&env(&d, 60.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        p.tick.pending = 0;
        let v = run(&env(&d, 120.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief a") && v.body.contains("brief b"));
    }

    #[test]
    fn coalesce_zero_fires_on_first_anomaly() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 3));
        let v = run(&env(&d, 0.0), &ctx("j"), &mut p, tiny(0.0));
        assert_eq!(v.outcome, Outcome::Wake);
        // Masked afterwards.
        assert_eq!(
            run(&env(&d, 10.0), &ctx("j"), &mut p, tiny(0.0)).outcome,
            Outcome::Quiet
        );
    }

    #[test]
    fn probe_tuning_overrides_a_bound_and_fatal_values_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 0));
        p.tune = Some(0.0);
        assert_eq!(
            run(&env(&d, 0.0), &ctx("j"), &mut p, Bounds::default()).outcome,
            Outcome::Wake
        );
        let d2 = tempfile::tempdir().unwrap();
        let mut q = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 0));
        q.tune = Some(f64::NAN);
        // NaN is refused in favour of the 240s default: the window opens instead of firing or raising.
        assert_eq!(
            run(&env(&d2, 0.0), &ctx("j"), &mut q, Bounds::default()).outcome,
            Outcome::Quiet
        );
        let d3 = tempfile::tempdir().unwrap();
        let mut r = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 0));
        r.tune = Some(f64::INFINITY);
        assert_eq!(
            run(&env(&d3, 0.0), &ctx("j"), &mut r, Bounds::default()).outcome,
            Outcome::Quiet
        );
    }

    #[test]
    fn wake_footer_is_emitted_once() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick(
            "h",
            vec![
                obs("a", Severity::Wake),
                obs("b", Severity::Wake),
                obs("c", Severity::Wake),
            ],
            0,
        ));
        p.suffix = "FOOTER".into();
        let v = run(&env(&d, 0.0), &ctx("j"), &mut p, tiny(0.0));
        assert_eq!(v.body.matches("FOOTER").count(), 1);
        assert!(v.body.ends_with("FOOTER"));
    }

    #[test]
    fn many_briefs_are_capped_with_a_more_marker() {
        let o: Vec<Observation> = (0..12)
            .map(|i| obs(&format!("k{i}"), Severity::Wake))
            .collect();
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", o, 0));
        let v = run(&env(&d, 0.0), &ctx("j"), &mut p, tiny(0.0));
        assert!(v.body.contains("(+4 more)"));
    }

    #[test]
    fn revision_window_dropped_by_epoch_change_but_sticky_survives() {
        let d = tempfile::tempdir().unwrap();
        let b = tiny(100.0);
        let mut p = Fake::new(tick(
            "h1",
            vec![
                obs("red", Severity::Wake),
                obs("talk", Severity::Wake).never(),
            ],
            2,
        ));
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        // Head moves; probe no longer reports the comment; the red check is gone with the old head.
        p.tick = tick("h2", vec![], 2);
        let v = run(&env(&d, 30.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Quiet);
        let st = load_state(&state_path(d.path(), "gh-pr", "o/r#1", "j"));
        assert!(st.coalescing.contains_key("~talk"));
        assert!(!st.coalescing.contains_key("=red"));
        // The sticky entry fires on its own floor even though pending > 0.
        let v = run(&env(&d, 100.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief talk"));
    }

    #[test]
    fn sticky_alerts_survive_an_epoch_change_without_replay() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick(
            "h1",
            vec![
                obs("c1", Severity::Wake).never(),
                obs("red", Severity::Wake),
            ],
            0,
        ));
        assert_eq!(
            run(&env(&d, 0.0), &ctx("j"), &mut p, tiny(0.0)).outcome,
            Outcome::Wake
        );
        // Force-push: same comment still observed, new head, red again on new head.
        p.tick.epoch = "h2".into();
        let v = run(&env(&d, 60.0), &ctx("j"), &mut p, tiny(0.0));
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief red"));
        assert!(!v.body.contains("brief c1"), "comment must not be replayed");
    }

    #[test]
    fn fresh_head_observation_gets_a_full_floor_despite_carried_sticky() {
        let d = tempfile::tempdir().unwrap();
        let b = tiny(100.0);
        let mut p = Fake::new(tick("h1", vec![obs("talk", Severity::Wake).never()], 0));
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        // Past the floor on the transition tick, a new head brings a fresh `ready`.
        p.tick = tick(
            "h2",
            vec![
                obs("talk", Severity::Wake).never(),
                obs("ready", Severity::Wake),
            ],
            0,
        );
        let v = run(&env(&d, 150.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief talk"));
        assert!(
            !v.body.contains("brief ready"),
            "ready must serve its own floor"
        );
        let v = run(&env(&d, 260.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief ready"));
    }

    #[test]
    fn cleared_anomaly_is_pruned_but_unreported_sticky_is_not() {
        let d = tempfile::tempdir().unwrap();
        let b = tiny(100.0);
        let mut p = Fake::new(tick(
            "h",
            vec![
                obs("red", Severity::Wake),
                obs("talk", Severity::Wake).never(),
            ],
            3,
        ));
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        p.tick = tick("h", vec![], 3);
        run(&env(&d, 10.0), &ctx("j"), &mut p, b);
        let st = load_state(&state_path(d.path(), "gh-pr", "o/r#1", "j"));
        assert!(!st.coalescing.contains_key("=red"));
        assert!(st.coalescing.contains_key("~talk"));
    }

    #[test]
    fn the_two_key_spaces_do_not_collide() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick(
            "h",
            vec![
                obs("same", Severity::Wake),
                obs("same", Severity::Wake).never(),
            ],
            0,
        ));
        let v = run(&env(&d, 0.0), &ctx("j"), &mut p, tiny(0.0));
        assert_eq!(v.body.matches("brief same").count(), 2);
    }

    #[test]
    fn partial_fire_keeps_the_remainder_with_its_own_stamp() {
        let d = tempfile::tempdir().unwrap();
        let b = tiny(100.0);
        let mut p = Fake::new(tick(
            "h",
            vec![
                obs("red", Severity::Wake),
                obs("talk", Severity::Wake).never(),
            ],
            3,
        ));
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        let v = run(&env(&d, 100.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief talk") && !v.body.contains("brief red"));
        let st = load_state(&state_path(d.path(), "gh-pr", "o/r#1", "j"));
        assert_eq!(st.coalescing["=red"].opened_at, Some(0.0));
    }

    #[test]
    fn entry_joining_after_partial_fire_serves_its_own_floor() {
        let d = tempfile::tempdir().unwrap();
        let b = tiny(100.0);
        let mut p = Fake::new(tick("h", vec![obs("t1", Severity::Wake).never()], 0));
        run(&env(&d, 0.0), &ctx("j"), &mut p, b);
        assert_eq!(
            run(&env(&d, 100.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Wake
        );
        p.tick.observations.push(obs("t2", Severity::Wake).never());
        assert_eq!(
            run(&env(&d, 110.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        assert_eq!(
            run(&env(&d, 210.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Wake
        );
    }

    #[test]
    fn blind_probe_falls_back_then_reports_at_threshold_and_dedupes() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(Tick::blind("gh down"));
        let b = Bounds {
            max_consecutive_errors: 3,
            ..Default::default()
        };
        for i in 0..2 {
            let v = run(&env(&d, i as f64), &ctx("j"), &mut p, b);
            assert_eq!(v.outcome, Outcome::Fallback);
            assert!(v.blind);
        }
        let v = run(&env(&d, 2.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("blind"));
        // Past the threshold (>=, not ==) but deduped.
        let v = run(&env(&d, 3.0), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Fallback);
        assert!(v.blind && v.body.contains("deduped"));
        // Re-alerts after the window.
        let v = run(&env(&d, 3.0 + DEFAULT_REALERT_SECS), &ctx("j"), &mut p, b);
        assert_eq!(v.outcome, Outcome::Wake);
    }

    #[test]
    fn missed_delivery_cannot_strand_a_count_past_the_threshold() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(Tick::blind("x"));
        let path = state_path(d.path(), "gh-pr", "o/r#1", "j");
        let st = State {
            errors: 40, // far past the threshold, no blind marker
            ..Default::default()
        };
        assert!(save_state(&path, &st));
        let v = run(&env(&d, 5.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Wake);
    }

    #[test]
    fn recovered_streak_clears_the_blind_marker() {
        let d = tempfile::tempdir().unwrap();
        let b = Bounds {
            max_consecutive_errors: 1,
            ..Default::default()
        };
        let mut p = Fake::new(Tick::blind("x"));
        assert_eq!(
            run(&env(&d, 0.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Wake
        );
        p.tick = tick("h", vec![], 0);
        assert_eq!(
            run(&env(&d, 1.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Quiet
        );
        p.tick = Tick::blind("x");
        // New streak alerts promptly instead of inheriting the old dedupe.
        assert_eq!(
            run(&env(&d, 2.0), &ctx("j"), &mut p, b).outcome,
            Outcome::Wake
        );
    }

    #[test]
    fn observations_ignored_when_fetch_failed() {
        let d = tempfile::tempdir().unwrap();
        let mut t = Tick::blind("x");
        t.observations.push(obs("red", Severity::Immediate));
        let mut p = Fake::new(t);
        let v = run(&env(&d, 0.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Fallback);
        assert!(v.blind);
    }

    #[test]
    fn malformed_state_degrades_to_fresh() {
        let d = tempfile::tempdir().unwrap();
        let path = state_path(d.path(), "gh-pr", "o/r#1", "j");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for junk in [
            "not json",
            "[1,2]",
            "{\"alerted\":[1],\"errors\":-3,\"coalescing\":5}",
            "{\"alerted\":{\"=a\":1e999}}",
        ] {
            std::fs::write(&path, junk).unwrap();
            let st = load_state(&path);
            assert!(st.alerted.is_empty() && st.errors == 0, "{junk}");
            let mut p = Fake::new(tick("h", vec![obs("a", Severity::Wake)], 0));
            assert_eq!(
                run(&env(&d, 0.0), &ctx("j"), &mut p, tiny(0.0)).outcome,
                Outcome::Wake
            );
        }
    }

    #[test]
    fn legacy_window_shapes_are_adopted() {
        let d = tempfile::tempdir().unwrap();
        let path = state_path(d.path(), "gh-pr", "o/r#1", "j");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"epoch":"h","alerted":{"old":50},"coalesce_started_at":100,"coalescing":{"red":"legacy brief"}}"#,
        )
        .unwrap();
        let st = load_state(&path);
        assert_eq!(st.alerted["=old"], 50.0);
        assert_eq!(st.coalescing["=red"].opened_at, Some(100.0));
        // Old window keeps the age it had: a floor of 100 is already served at t=200.
        let mut p = Fake::new(tick("h", vec![obs("red", Severity::Wake)], 0));
        let v = run(&env(&d, 200.0), &ctx("j"), &mut p, tiny(100.0));
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("brief red"));
    }

    #[test]
    fn state_path_separates_jobs_and_fold_equivalent_subjects() {
        let d = Path::new("/x");
        assert_ne!(
            state_path(d, "gh-pr", "o/r#1", "a"),
            state_path(d, "gh-pr", "o/r#1", "b")
        );
        assert_ne!(
            state_path(d, "gh-pr", "o/r#1", "a"),
            state_path(d, "gh-pr", "o_r#1", "a")
        );
        let p = state_path(d, "gh-pr", "o/r#1", "a");
        assert!(p.starts_with("/x/gh-pr"));
        assert!(!p.file_name().unwrap().to_string_lossy().contains('/'));
    }

    #[test]
    fn unwritable_state_delivers_instead_of_swallowing_the_window() {
        let d = tempfile::tempdir().unwrap();
        // Make the watch directory impossible to create: a FILE where the kind directory goes.
        std::fs::write(d.path().join("gh-pr"), "in the way").unwrap();
        let mut p = Fake::new(tick("h", vec![obs("red", Severity::Wake)], 5));
        let v = run(&env(&d, 0.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("state directory is unwritable"));
        // And a failing probe on unwritable state alerts on every tick.
        let mut q = Fake::new(Tick::blind("x"));
        let v = run(&env(&d, 1.0), &ctx("j"), &mut q, Bounds::default());
        assert_eq!(v.outcome, Outcome::Wake);
        assert!(v.body.contains("inoperative"));
    }

    #[test]
    fn quiet_ticks_do_not_rewrite_unchanged_state() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![], 2));
        run(&env(&d, 0.0), &ctx("j"), &mut p, Bounds::default());
        let path = state_path(d.path(), "gh-pr", "o/r#1", "j");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let v = run(&env(&d, 30.0), &ctx("j"), &mut p, Bounds::default());
        assert_eq!(v.outcome, Outcome::Quiet);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn a_tick_holding_a_window_writes_every_tick() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(tick("h", vec![obs("red", Severity::Wake)], 2));
        run(&env(&d, 0.0), &ctx("j"), &mut p, Bounds::default());
        let path = state_path(d.path(), "gh-pr", "o/r#1", "j");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        run(&env(&d, 30.0), &ctx("j"), &mut p, Bounds::default());
        assert_ne!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn poll_panic_is_fallback_not_silence() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(Tick::default());
        p.panics = true;
        let v = poll_with(&env(&d, 0.0), "j", "", &mut p);
        assert_eq!(v.outcome, Outcome::Fallback);
        assert!(!v.blind);
    }

    #[test]
    fn poll_maps_blind_skip_to_fallback_and_ordinary_skip_to_quiet() {
        let d = tempfile::tempdir().unwrap();
        let mut p = Fake::new(Tick::blind("x"));
        assert_eq!(
            poll_with(&env(&d, 0.0), "j", "", &mut p).outcome,
            Outcome::Fallback
        );
        let mut q = Fake::new(tick("h", vec![], 0));
        assert_eq!(
            poll_with(&env(&d, 0.0), "j", "", &mut q).outcome,
            Outcome::Quiet
        );
    }

    #[test]
    fn sanitize_label_strips_markup_and_caps() {
        assert_eq!(sanitize_label("ci <b>x</b>\n`rm`"), "ci _b_x_/b___rm_");
        assert_eq!(sanitize_label(&"a".repeat(500)).len(), 120);
    }
}
