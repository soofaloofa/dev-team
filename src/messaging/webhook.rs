//! Inbound agent webhook with authentication, plus the outbound callback transport.
//!
//! `POST <path>` starts an agent turn for an external caller (CI, a monitoring system, a chat
//! bridge). Admission order, as in KiroCrew: per-peer auth throttle, bearer lookup (sha256 of every
//! stored token compared in constant time), per-source enabled gate, bounded body (already read by
//! the HTTP layer), HMAC signature + replay check when the source requires it, JSON validation,
//! agent resolution, capacity gate, then the turn.
//!
//! Tokens are stored as sha256 digests only (the raw secret is shown once, at creation). A signing
//! secret is the one live secret kept, because an HMAC verifier must recompute it; the file is
//! `0600` in a private directory and listings never include it.
use super::driver::Driver;
use super::http::{Handler, Request, Response};
use super::*;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TOKEN_PREFIX: &str = "dt_whk_";
pub const SIGNING_PREFIX: &str = "dt_whs_";
pub const MAX_TOKENS: usize = 20;
pub const SIGNATURE_WINDOW_SECS: i64 = 300;
pub const SEEN_MAX: usize = 4096;
pub const MAX_RUNS: usize = 50;
pub const TIMESTAMP_HEADER: &str = "x-devteam-timestamp";
pub const SIGNATURE_HEADER: &str = "x-devteam-signature";
pub const SESSION_PREFIX: &str = "hook:";

// Distinct failure strings so a caller can tell a missing header from clock skew from a rewritten body.
pub const SIG_MISSING: &str = "signature required";
pub const SIG_TIMESTAMP: &str = "invalid signature timestamp";
pub const SIG_WINDOW: &str = "signature timestamp outside window";
pub const SIG_MALFORMED: &str = "malformed signature header";
pub const SIG_MISMATCH: &str = "signature mismatch";
pub const SIG_REPLAY: &str = "signature already used";
pub const SIG_NO_SECRET: &str = "signing secret unavailable";
pub const SIG_SATURATED: &str = "replay protection saturated, retry shortly";

type HmacSha256 = Hmac<sha2::Sha256>;

fn random_alnum(n: usize) -> String {
    let mut s = String::new();
    while s.len() < n {
        s.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    s.truncate(n);
    s
}

fn sha_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `sha256=<hex>` over `"{timestamp}.{body}"`.
pub fn sign_payload(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut m = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    m.update(timestamp.as_bytes());
    m.update(b".");
    m.update(body);
    format!("sha256={}", hex::encode(m.finalize().into_bytes()))
}

/// Bounded set of signatures already accepted inside the window.
#[derive(Default)]
pub struct ReplayGuard {
    seen: Mutex<HashMap<String, i64>>,
}

impl ReplayGuard {
    fn seen(&self, sig: &str, now: i64) -> bool {
        self.seen
            .lock()
            .unwrap()
            .get(sig)
            .is_some_and(|ts| now - *ts <= 2 * SIGNATURE_WINDOW_SECS)
    }

    fn check_and_insert(&self, sig: &str, now: i64) -> Result<(), &'static str> {
        let mut s = self.seen.lock().unwrap();
        // A request stamped up to a window in the future stays valid until a window past its
        // stamp, so a signature must be remembered for twice the window.
        s.retain(|_, ts| now - *ts <= 2 * SIGNATURE_WINDOW_SECS);
        if s.contains_key(sig) {
            return Err(SIG_REPLAY);
        }
        if s.len() >= SEEN_MAX {
            return Err(SIG_SATURATED);
        }
        s.insert(sig.to_string(), now);
        Ok(())
    }
}

/// Verify a signed request: header shape, timestamp window, constant-time compare, replay.
pub fn verify_signature(
    secret: Option<&str>,
    ts_header: Option<&str>,
    sig_header: Option<&str>,
    body: &[u8],
    now: i64,
    guard: &ReplayGuard,
) -> Result<(), &'static str> {
    let sig = verify_signature_deferred(secret, ts_header, sig_header, body, now, guard)?;
    guard.check_and_insert(&sig, now)
}

/// As `verify_signature`, but only checks for a replay; it does not consume the signature. The
/// caller records the returned signature (`ReplayGuard::check_and_insert`) once the request is
/// really accepted, so a request rejected for capacity can be retried unchanged.
pub fn verify_signature_deferred(
    secret: Option<&str>,
    ts_header: Option<&str>,
    sig_header: Option<&str>,
    body: &[u8],
    now: i64,
    guard: &ReplayGuard,
) -> Result<String, &'static str> {
    let (Some(ts), Some(sig)) = (ts_header, sig_header) else {
        return Err(SIG_MISSING);
    };
    let secret = secret.filter(|s| !s.is_empty()).ok_or(SIG_NO_SECRET)?;
    // A unix second needs 10 digits; refuse absurd lengths before parsing.
    if ts.is_empty() || ts.len() > 20 || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SIG_TIMESTAMP);
    }
    let t: i64 = ts.parse().map_err(|_| SIG_TIMESTAMP)?;
    if (now - t).abs() > SIGNATURE_WINDOW_SECS {
        return Err(SIG_WINDOW);
    }
    let Some(hexsig) = sig.strip_prefix("sha256=") else {
        return Err(SIG_MALFORMED);
    };
    if hexsig.len() != 64 || !hexsig.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SIG_MALFORMED);
    }
    let want = sign_payload(secret, ts, body);
    if !ct_eq(&want, &sig.to_ascii_lowercase()) {
        return Err(SIG_MISMATCH);
    }
    if guard.seen(&want, now) {
        return Err(SIG_REPLAY);
    }
    Ok(want)
}

// ---------------------------------------------------------------------------------------------
// token store
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TokenEntry {
    pub id: String,
    pub label: String,
    /// Agent every request from this source runs as. Empty = the configured default.
    #[serde(default)]
    pub agent: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub require_signature: bool,
    pub token_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret: Option<String>,
    pub created: String,
    #[serde(default)]
    pub last_used: Option<String>,
}
fn yes() -> bool {
    true
}

impl TokenEntry {
    /// Listing form: no hash, no signing secret.
    pub fn public(&self) -> Value {
        json!({"id":self.id,"label":self.label,"agent":self.agent,"enabled":self.enabled,
               "require_signature":self.require_signature,"created":self.created,"last_used":self.last_used})
    }
}

pub struct Minted {
    pub entry: TokenEntry,
    /// Shown once; unrecoverable afterwards.
    pub token: String,
    pub signing_secret: Option<String>,
}

pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::home().join("webhooks").join("tokens.json"))
    }

    fn read(&self) -> Vec<TokenEntry> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn write(&self, v: &[TokenEntry]) -> Result<()> {
        crate::filemode::write_private_atomic(&self.path, &serde_json::to_vec_pretty(v)?)?;
        Ok(())
    }

    fn locked<T>(&self, f: impl FnOnce(&mut Vec<TokenEntry>) -> Result<T>) -> Result<T> {
        let _g = crate::store::FileLock::acquire(&self.path)?;
        let mut v = self.read();
        let r = f(&mut v)?;
        self.write(&v)?;
        Ok(r)
    }

    pub fn create(&self, label: &str, agent: &str, require_signature: bool) -> Result<Minted> {
        let label: String = label.chars().filter(|c| !c.is_control()).take(64).collect();
        if label.trim().is_empty() {
            return Err(anyhow!("label must not be empty"));
        }
        let token = format!("{TOKEN_PREFIX}{}", random_alnum(32));
        let secret = require_signature.then(|| format!("{SIGNING_PREFIX}{}", random_alnum(43)));
        let entry = TokenEntry {
            id: random_alnum(10),
            label,
            agent: agent.trim().to_string(),
            enabled: true,
            require_signature,
            token_hash: sha_hex(&token),
            signing_secret: secret.clone(),
            created: chrono::Utc::now().to_rfc3339(),
            last_used: None,
        };
        let e2 = entry.clone();
        self.locked(|v| {
            if v.len() >= MAX_TOKENS {
                return Err(anyhow!("at most {MAX_TOKENS} webhook tokens"));
            }
            v.push(e2);
            Ok(())
        })?;
        Ok(Minted {
            entry,
            token,
            signing_secret: secret,
        })
    }

    pub fn list(&self) -> Vec<TokenEntry> {
        self.read()
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        self.locked(|v| {
            let n = v.len();
            v.retain(|e| e.id != id);
            Ok(v.len() != n)
        })
    }

    pub fn set_enabled(&self, id: &str, on: bool) -> Result<bool> {
        self.locked(|v| match v.iter_mut().find(|e| e.id == id) {
            Some(e) => {
                e.enabled = on;
                Ok(true)
            }
            None => Ok(false),
        })
    }

    /// Entry whose sha256 matches `raw`. Every entry is compared (no early exit on a hit).
    pub fn lookup(&self, raw: &str) -> Option<TokenEntry> {
        let h = sha_hex(raw);
        let mut found = None;
        for e in self.read() {
            if ct_eq(&e.token_hash, &h) && found.is_none() {
                found = Some(e);
            }
        }
        found
    }

    pub fn touch(&self, id: &str) {
        let _ = self.locked(|v| {
            if let Some(e) = v.iter_mut().find(|e| e.id == id) {
                e.last_used = Some(chrono::Utc::now().to_rfc3339());
            }
            Ok(())
        });
    }
}

// ---------------------------------------------------------------------------------------------
// run history + throttle
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunRecord {
    pub id: String,
    pub at: String,
    pub token_id: String,
    pub session_key: String,
    /// completed | error | timeout | rejected_capacity | unauthorized | disabled | rejected_body
    pub outcome: String,
    pub detail: String,
}

/// Security-event-log entry for a webhook admission or result (denied attempts included), so
/// brute-force and abuse are auditable. Never carries the bearer token.
fn sel_audit(action: &str, token_id: &str, session_key: &str, detail: &str) {
    use crate::store::sel::{emit, outcome, SecurityEvent};
    let out = match action {
        "completed" => outcome::COMPLETED,
        "accepted" => outcome::APPROVED,
        "error" | "timeout" => outcome::FAILED,
        _ => outcome::DENIED,
    };
    let mut ev = SecurityEvent::new("webhook", action, out)
        .with_source("webhook")
        .with_resources(session_key)
        .with_error(
            &crate::redact::redact(detail)
                .chars()
                .take(200)
                .collect::<String>(),
        );
    ev.caller_identity = token_id.to_string();
    emit(ev);
}

pub struct RunStore {
    path: Option<PathBuf>,
    runs: Mutex<VecDeque<RunRecord>>,
}

impl RunStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let runs = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<VecDeque<RunRecord>>(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            runs: Mutex::new(runs),
        }
    }
    pub fn record(&self, token_id: &str, session_key: &str, outcome: &str, detail: &str) {
        sel_audit(outcome, token_id, session_key, detail);
        let mut r = self.runs.lock().unwrap();
        r.push_back(RunRecord {
            id: random_alnum(8),
            at: chrono::Utc::now().to_rfc3339(),
            token_id: token_id.into(),
            session_key: session_key.into(),
            outcome: outcome.into(),
            detail: crate::redact::redact(detail).chars().take(200).collect(),
        });
        while r.len() > MAX_RUNS {
            r.pop_front();
        }
        if let Some(p) = &self.path {
            let _ = crate::filemode::write_private_atomic(
                p,
                &serde_json::to_vec(&*r).unwrap_or_default(),
            );
        }
    }
    pub fn all(&self) -> Vec<RunRecord> {
        self.runs.lock().unwrap().iter().cloned().collect()
    }
    /// Newest turn outcome for `(token, session_key)`.
    pub fn turn_outcome(&self, token_id: &str, session_key: &str) -> Option<RunRecord> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|r| {
                r.token_id == token_id
                    && r.session_key == session_key
                    && matches!(r.outcome.as_str(), "completed" | "error" | "timeout")
            })
            .cloned()
    }
}

/// Per-peer failed-auth throttle: `max` failures per `window` seconds, then refuse without work.
pub struct AuthThrottle {
    max: usize,
    window: i64,
    fails: Mutex<HashMap<String, VecDeque<i64>>>,
}

impl AuthThrottle {
    pub fn new(max: usize, window: i64) -> Self {
        Self {
            max,
            window,
            fails: Mutex::new(HashMap::new()),
        }
    }
    pub fn blocked(&self, peer: &str, now: i64) -> bool {
        let mut f = self.fails.lock().unwrap();
        match f.get_mut(peer) {
            Some(q) => {
                while q.front().is_some_and(|t| now - *t > self.window) {
                    q.pop_front();
                }
                q.len() >= self.max
            }
            None => false,
        }
    }
    pub fn fail(&self, peer: &str, now: i64) {
        let mut f = self.fails.lock().unwrap();
        if f.len() > 4096 {
            f.retain(|_, q| q.back().is_some_and(|t| now - *t <= self.window));
        }
        f.entry(peer.to_string()).or_default().push_back(now);
    }
}

// ---------------------------------------------------------------------------------------------
// outbound transport
// ---------------------------------------------------------------------------------------------

/// Callback url, signing secret and the caller's own session key.
type Route = (String, Option<String>, String);

/// Delivers replies by POSTing JSON to the `callbackUrl` registered for a session key, signed with
/// the source's signing secret when it has one.
#[derive(Default)]
pub struct WebhookTransport {
    /// internal key -> (callback url, signing secret, the caller's own session key)
    routes: Mutex<HashMap<String, Route>>,
    http: reqwest::Client,
}

impl WebhookTransport {
    pub fn new() -> Self {
        Self {
            routes: Mutex::new(HashMap::new()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
        }
    }
    pub fn register(&self, session_key: &str, url: &str, secret: Option<&str>) {
        self.register_as(session_key, session_key, url, secret);
    }
    /// Route replies for `internal` to `url`, reporting `client_key` in the payload.
    pub fn register_as(&self, internal: &str, client_key: &str, url: &str, secret: Option<&str>) {
        self.routes.lock().unwrap().insert(
            internal.to_string(),
            (
                url.to_string(),
                secret.map(String::from),
                client_key.to_string(),
            ),
        );
    }
    pub fn forget(&self, session_key: &str) {
        self.routes.lock().unwrap().remove(session_key);
    }
}

#[async_trait]
impl Transport for WebhookTransport {
    fn name(&self) -> &str {
        "webhook"
    }
    fn max_chars(&self) -> usize {
        1_000_000
    }
    /// Machine consumers get the canonical text, pipes and all.
    fn table_mode(&self) -> super::render::TableMode {
        super::render::TableMode::Off
    }
    async fn send(&self, to: &ChatRef, text: &str) -> Result<Option<String>> {
        let (url, secret, client_key) = self
            .routes
            .lock()
            .unwrap()
            .get(&to.channel)
            .cloned()
            .ok_or_else(|| anyhow!("no callback registered for {}", to.channel))?;
        let body = serde_json::to_vec(&json!({"sessionKey": client_key, "text": text}))?;
        let mut rq = self
            .http
            .post(&url)
            .header("Content-Type", "application/json");
        if let Some(s) = secret {
            let ts = now_secs().to_string();
            rq = rq
                .header("X-DevTeam-Timestamp", &ts)
                .header("X-DevTeam-Signature", sign_payload(&s, &ts, &body));
        }
        let resp = rq.body(body).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("callback returned {}", resp.status()));
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------------
// service
// ---------------------------------------------------------------------------------------------

pub struct WebhookService {
    cfg: WebhookCfg,
    default_agent: String,
    store: TokenStore,
    runs: Arc<RunStore>,
    driver: Arc<Driver>,
    transport: Arc<WebhookTransport>,
    guard: ReplayGuard,
    throttle: AuthThrottle,
    inflight: Arc<AtomicUsize>,
    /// Internal session keys with a turn in flight (one at a time per key).
    busy: Arc<Mutex<std::collections::HashSet<String>>>,
}

/// `hook:<token id>:<hash of the caller's key>`: unique per (source, key) with no ambiguity from
/// separator characters, and safe to use as a session id.
fn internal_key(token_id: &str, client_key: &str) -> String {
    let h = sha_hex(client_key);
    format!("{SESSION_PREFIX}{token_id}:{}", &h[..32])
}

struct BusyGuard(Arc<Mutex<std::collections::HashSet<String>>>, String);
impl BusyGuard {
    fn take(set: &Arc<Mutex<std::collections::HashSet<String>>>, key: &str) -> Option<Self> {
        set.lock()
            .unwrap()
            .insert(key.to_string())
            .then(|| Self(set.clone(), key.to_string()))
    }
}
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

struct InflightSlot(Arc<AtomicUsize>);
impl Drop for InflightSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn err(status: u16, code: &str) -> Response {
    Response::json(status, &json!({"ok": false, "error": code}))
}

impl WebhookService {
    pub fn new(
        cfg: WebhookCfg,
        default_agent: String,
        store: TokenStore,
        runs: Arc<RunStore>,
        driver: Arc<Driver>,
        transport: Arc<WebhookTransport>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            default_agent,
            store,
            runs,
            driver,
            transport,
            guard: ReplayGuard::default(),
            throttle: AuthThrottle::new(10, 60),
            inflight: Arc::new(AtomicUsize::new(0)),
            busy: Arc::new(Mutex::new(Default::default())),
        })
    }

    pub fn runs(&self) -> &Arc<RunStore> {
        &self.runs
    }

    /// Steps shared by the agent and status routes: throttle then bearer lookup.
    fn authenticate(&self, req: &Request) -> Result<TokenEntry, Response> {
        let now = now_secs();
        if self.throttle.blocked(&req.peer, now) {
            sel_audit("throttled", "", "", "too many auth failures");
            return Err(err(429, "too_many_auth_failures"));
        }
        let Some(raw) = req.bearer() else {
            // No credential presented: nothing to count against the peer.
            sel_audit("unauthorized", "", "", "no bearer token");
            return Err(err(401, "unauthorized"));
        };
        match self.store.lookup(raw) {
            Some(e) => Ok(e),
            None => {
                self.throttle.fail(&req.peer, now);
                self.runs.record("", "", "unauthorized", "bad bearer token");
                Err(err(401, "unauthorized"))
            }
        }
    }

    fn callback_allowed(&self, url: &str) -> bool {
        let Ok(u) = reqwest::Url::parse(url) else {
            return false;
        };
        matches!(u.scheme(), "http" | "https")
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| {
                self.cfg
                    .callback_hosts
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(h))
            })
    }

    pub async fn handle_agent(self: &Arc<Self>, req: Request) -> Response {
        let tok = match self.authenticate(&req) {
            Ok(t) => t,
            Err(r) => return r,
        };
        if !tok.enabled {
            self.runs.record(&tok.id, "", "disabled", "source paused");
            return err(503, "source_disabled");
        }
        let mut sig_key: Option<String> = None;
        if tok.require_signature {
            match verify_signature_deferred(
                tok.signing_secret.as_deref(),
                req.header(TIMESTAMP_HEADER)
                    .or_else(|| req.header("x-kirocrew-timestamp")),
                req.header(SIGNATURE_HEADER)
                    .or_else(|| req.header("x-kirocrew-signature")),
                &req.body,
                now_secs(),
                &self.guard,
            ) {
                Ok(k) => sig_key = Some(k),
                Err(why) => {
                    self.throttle.fail(&req.peer, now_secs());
                    self.runs.record(&tok.id, "", "unauthorized", why);
                    return Response::json(
                        401,
                        &json!({"ok": false, "error": "unauthorized", "detail": why}),
                    );
                }
            }
        }
        self.store.touch(&tok.id);
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v @ Value::Object(_)) => v,
            _ => {
                self.runs
                    .record(&tok.id, "", "rejected_body", "body is not a JSON object");
                return err(400, "invalid_json");
            }
        };
        let message = body
            .get("message")
            .or_else(|| body.get("prompt"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if message.is_empty() {
            return err(400, "message_required");
        }
        let session_key = match body.get("sessionKey") {
            None | Some(Value::Null) => format!("{SESSION_PREFIX}{}", random_alnum(12)),
            Some(Value::String(s))
                if s.starts_with(SESSION_PREFIX)
                    && s.len() <= 100
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || ":-_.".contains(c)) =>
            {
                s.clone()
            }
            _ => return err(400, "invalid_session_key"),
        };
        let agent = if tok.agent.is_empty() {
            self.default_agent.clone()
        } else {
            tok.agent.clone()
        };
        if let Some(a) = body.get("agent").and_then(|v| v.as_str()) {
            if !a.is_empty() && a != agent {
                return err(409, "agent_conflict");
            }
        }
        let callback = match body.get("callbackUrl") {
            None | Some(Value::Null) => None,
            Some(Value::String(u)) if self.callback_allowed(u) => Some(u.clone()),
            _ => return err(400, "callback_not_allowed"),
        };
        let wait = body.get("wait").and_then(|v| v.as_bool()).unwrap_or(false);

        let n = self.inflight.fetch_add(1, Ordering::SeqCst);
        if n >= self.cfg.max_concurrency.max(1) {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            self.runs
                .record(&tok.id, &session_key, "rejected_capacity", "");
            return err(503, "rejected_capacity").with_header("Retry-After", "5");
        }
        let slot = InflightSlot(self.inflight.clone());
        // The signature is consumed only now that nothing else can reject the request.
        if let Some(k) = &sig_key {
            if let Err(why) = self.guard.check_and_insert(k, now_secs()) {
                self.throttle.fail(&req.peer, now_secs());
                self.runs.record(&tok.id, "", "unauthorized", why);
                return Response::json(
                    401,
                    &json!({"ok": false, "error": "unauthorized", "detail": why}),
                );
            }
        }
        // Sessions are private to the source that created them: the model-visible key is the
        // caller's, but history and callbacks live under a key namespaced by token.
        let internal = internal_key(&tok.id, &session_key);
        let Some(busy) = BusyGuard::take(&self.busy, &internal) else {
            self.runs.record(&tok.id, &session_key, "rejected_busy", "");
            return err(409, "session_busy");
        };

        sel_audit("accepted", &tok.id, &session_key, "");
        if let Some(u) = &callback {
            self.transport
                .register_as(&internal, &session_key, u, tok.signing_secret.as_deref());
        }
        let this = self.clone();
        let (sk, ik, tid, msg, agent2) = (
            session_key.clone(),
            internal,
            tok.id.clone(),
            message.to_string(),
            agent,
        );
        let job = tokio::spawn(async move {
            let _slot = slot;
            let _busy = busy;
            let chat = ChatRef::new("webhook", &ik, None);
            let timeout = Duration::from_secs(this.cfg.wait_timeout_secs.max(1) * 10);
            let res =
                tokio::time::timeout(timeout, this.driver.run_text(&chat, Some(&agent2), &msg))
                    .await;
            let (outcome, detail, text) = match res {
                Ok(Ok(t)) => ("completed", String::new(), Some(t)),
                Ok(Err(e)) => ("error", format!("{e:#}"), None),
                Err(_) => ("timeout", "turn timed out".to_string(), None),
            };
            this.runs.record(&tid, &sk, outcome, &detail);
            if let (Some(t), Some(_)) = (&text, &callback) {
                if let Err(e) = this.transport.send(&chat, &crate::redact::redact(t)).await {
                    tracing::warn!("webhook callback failed: {e:#}");
                }
            }
            this.transport.forget(&ik);
            (outcome, text)
        });
        if wait {
            let limit = Duration::from_secs(self.cfg.wait_timeout_secs.max(1));
            match tokio::time::timeout(limit, job).await {
                Ok(Ok(("completed", Some(t)))) => Response::json(
                    200,
                    &json!({"ok": true, "sessionKey": session_key, "outcome": "completed", "text": crate::redact::redact(&t)}),
                ),
                Ok(Ok((outcome, _))) => Response::json(
                    500,
                    &json!({"ok": false, "sessionKey": session_key, "outcome": outcome}),
                ),
                // Still running: hand back the key to poll.
                _ => Response::json(
                    202,
                    &json!({"ok": true, "sessionKey": session_key, "status": "running"}),
                ),
            }
        } else {
            Response::json(
                202,
                &json!({"ok": true, "sessionKey": session_key, "status": "accepted"}),
            )
        }
    }

    /// `GET <path>/status?sessionKey=` with the same bearer: how a run this source started ended.
    pub async fn handle_status(self: &Arc<Self>, req: Request) -> Response {
        let tok = match self.authenticate(&req) {
            Ok(t) => t,
            Err(r) => return r,
        };
        let key = req
            .query
            .get("sessionKey")
            .map(String::as_str)
            .unwrap_or("");
        if !key.starts_with(SESSION_PREFIX) {
            return err(400, "invalid_session_key");
        }
        match self.runs.turn_outcome(&tok.id, key) {
            // Another source's run is indistinguishable from an unknown key.
            Some(r) => Response::json(
                200,
                &json!({"ok": true, "outcome": r.outcome, "endedAt": r.at}),
            ),
            None => err(404, "run_not_found"),
        }
    }
}

struct AgentRoute(Arc<WebhookService>);
#[async_trait]
impl Handler for AgentRoute {
    async fn handle(&self, req: Request) -> Response {
        self.0.handle_agent(req).await
    }
}
struct StatusRoute(Arc<WebhookService>);
#[async_trait]
impl Handler for StatusRoute {
    async fn handle(&self, req: Request) -> Response {
        self.0.handle_status(req).await
    }
}

/// Mount the webhook routes on `router` at `cfg.path` and `<path>/status`.
pub fn mount(router: http::Router, svc: &Arc<WebhookService>) -> http::Router {
    let p = svc.cfg.path.clone();
    router
        .route("POST", &p, Arc::new(AgentRoute(svc.clone())))
        .route(
            "GET",
            &format!("{p}/status"),
            Arc::new(StatusRoute(svc.clone())),
        )
}

#[cfg(test)]
mod tests {
    use super::driver::tests::*;
    use super::driver::*;
    use super::history::ChannelHistory;
    use super::http::tests::{raw, start};
    use super::http::Router;
    use super::*;

    fn svc(
        dir: &std::path::Path,
        runner: Arc<dyn TurnRunner>,
        cfg: WebhookCfg,
    ) -> (Arc<WebhookService>, TokenStore) {
        let mc = Arc::new(MessagingConfig::default());
        let tr: Transports = Default::default();
        let approver = Arc::new(ChatApprover::new(mc.clone(), tr.clone()));
        let d = Driver::new(mc, runner, approver, tr, ChannelHistory::default(), None);
        let s = WebhookService::new(
            cfg,
            "dev-team".into(),
            TokenStore::new(dir.join("tokens.json")),
            Arc::new(RunStore::new(Some(dir.join("runs.json")))),
            d,
            Arc::new(WebhookTransport::new()),
        );
        (s, TokenStore::new(dir.join("tokens.json")))
    }

    fn req(body: &str, token: Option<&str>) -> String {
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        format!(
            "POST /hooks/agent HTTP/1.1\r\n{auth}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn signature_roundtrip_and_failure_modes() {
        let g = ReplayGuard::default();
        let now = 1_700_000_000;
        let body = br#"{"message":"hi"}"#;
        let ts = now.to_string();
        let sig = sign_payload("sekret", &ts, body);
        assert_eq!(
            verify_signature(Some("sekret"), Some(&ts), Some(&sig), body, now, &g),
            Ok(())
        );
        // Same signature again: replay.
        assert_eq!(
            verify_signature(Some("sekret"), Some(&ts), Some(&sig), body, now, &g),
            Err(SIG_REPLAY)
        );
        let g = ReplayGuard::default();
        assert_eq!(
            verify_signature(Some("sekret"), None, None, body, now, &g),
            Err(SIG_MISSING)
        );
        assert_eq!(
            verify_signature(Some("sekret"), Some("abc"), Some(&sig), body, now, &g),
            Err(SIG_TIMESTAMP)
        );
        assert_eq!(
            verify_signature(
                Some("sekret"),
                Some(&"9".repeat(40)),
                Some(&sig),
                body,
                now,
                &g
            ),
            Err(SIG_TIMESTAMP)
        );
        let old = (now - 301).to_string();
        let s2 = sign_payload("sekret", &old, body);
        assert_eq!(
            verify_signature(Some("sekret"), Some(&old), Some(&s2), body, now, &g),
            Err(SIG_WINDOW)
        );
        assert_eq!(
            verify_signature(Some("sekret"), Some(&ts), Some("deadbeef"), body, now, &g),
            Err(SIG_MALFORMED)
        );
        assert_eq!(
            verify_signature(Some("sekret"), Some(&ts), Some(&sig), b"tampered", now, &g),
            Err(SIG_MISMATCH)
        );
        assert_eq!(
            verify_signature(Some("other"), Some(&ts), Some(&sig), body, now, &g),
            Err(SIG_MISMATCH)
        );
        assert_eq!(
            verify_signature(None, Some(&ts), Some(&sig), body, now, &g),
            Err(SIG_NO_SECRET)
        );
    }

    #[test]
    fn replay_guard_saturates_and_expires() {
        let g = ReplayGuard::default();
        for i in 0..SEEN_MAX {
            g.check_and_insert(&format!("s{i}"), 1000).unwrap();
        }
        assert_eq!(g.check_and_insert("new", 1000), Err(SIG_SATURATED));
        assert_eq!(
            g.check_and_insert("new", 1000 + 2 * SIGNATURE_WINDOW_SECS + 1),
            Ok(())
        );
    }

    #[test]
    fn future_dated_signature_is_remembered_until_it_expires() {
        let g = ReplayGuard::default();
        let (secret, body) = ("sekret", b"{}".as_slice());
        let now = 10_000;
        let ts = (now + SIGNATURE_WINDOW_SECS).to_string();
        let sig = sign_payload(secret, &ts, body);
        verify_signature(Some(secret), Some(&ts), Some(&sig), body, now, &g).unwrap();
        // Still inside its acceptance window (ts + 300) after the old purge point.
        let later = now + SIGNATURE_WINDOW_SECS + 1;
        assert_eq!(
            verify_signature(Some(secret), Some(&ts), Some(&sig), body, later, &g),
            Err(SIG_REPLAY)
        );
    }

    #[test]
    fn deferred_verification_does_not_consume_the_signature() {
        let g = ReplayGuard::default();
        let (secret, body) = ("sekret", b"{}".as_slice());
        let ts = "10000".to_string();
        let sig = sign_payload(secret, &ts, body);
        let k = verify_signature_deferred(Some(secret), Some(&ts), Some(&sig), body, 10_000, &g)
            .unwrap();
        // Rejected for capacity: an identical retry must still verify.
        assert!(
            verify_signature_deferred(Some(secret), Some(&ts), Some(&sig), body, 10_001, &g)
                .is_ok()
        );
        g.check_and_insert(&k, 10_001).unwrap();
        assert_eq!(
            verify_signature_deferred(Some(secret), Some(&ts), Some(&sig), body, 10_002, &g),
            Err(SIG_REPLAY)
        );
    }

    #[test]
    fn session_keys_are_namespaced_per_token_and_collision_free() {
        assert_ne!(internal_key("a", "hook:k"), internal_key("b", "hook:k"));
        assert_ne!(internal_key("a", "hook:a-b"), internal_key("a", "hook:a:b"));
        assert_eq!(internal_key("a", "hook:k"), internal_key("a", "hook:k"));
        let set = Arc::new(Mutex::new(Default::default()));
        let g = BusyGuard::take(&set, "k").unwrap();
        assert!(BusyGuard::take(&set, "k").is_none());
        drop(g);
        assert!(BusyGuard::take(&set, "k").is_some());
    }

    #[test]
    fn token_store_hash_only_and_limits() {
        let d = tempfile::tempdir().unwrap();
        let s = TokenStore::new(d.path().join("w").join("tokens.json"));
        let m = s.create("ci", "reviewer", true).unwrap();
        assert!(m.token.starts_with(TOKEN_PREFIX) && m.token.len() == TOKEN_PREFIX.len() + 32);
        assert!(m
            .signing_secret
            .as_ref()
            .unwrap()
            .starts_with(SIGNING_PREFIX));
        let raw = std::fs::read_to_string(d.path().join("w/tokens.json")).unwrap();
        assert!(!raw.contains(&m.token), "raw token must not be stored");
        assert!(s.lookup(&m.token).is_some() && s.lookup("dt_whk_nope").is_none());
        assert!(!s.list()[0].public().to_string().contains("token_hash"));
        assert!(!s.list()[0].public().to_string().contains("signing_secret"));
        #[cfg(unix)]
        assert_eq!(
            crate::filemode::mode_of(&d.path().join("w/tokens.json")).unwrap() & 0o077,
            0
        );
        assert!(s.set_enabled(&m.entry.id, false).unwrap());
        assert!(!s.lookup(&m.token).unwrap().enabled);
        assert!(s.remove(&m.entry.id).unwrap() && s.lookup(&m.token).is_none());
        assert!(s.create("  ", "", false).is_err());
        for i in 0..MAX_TOKENS {
            s.create(&format!("t{i}"), "", false).unwrap();
        }
        assert!(s.create("one too many", "", false).is_err());
    }

    #[test]
    fn throttle_blocks_after_failures_and_recovers() {
        let t = AuthThrottle::new(3, 60);
        for _ in 0..3 {
            assert!(!t.blocked("p", 100));
            t.fail("p", 100);
        }
        assert!(t.blocked("p", 101));
        assert!(!t.blocked("other", 101));
        assert!(!t.blocked("p", 161));
    }

    #[tokio::test]
    async fn end_to_end_auth_and_turn() {
        let d = tempfile::tempdir().unwrap();
        let (s, store) = svc(
            d.path(),
            EchoRunner::new(false),
            WebhookCfg {
                enabled: true,
                ..Default::default()
            },
        );
        let m = store.create("ci", "", false).unwrap();
        let (addr, _stop) = start(Arc::new(mount(Router::new(), &s))).await;

        let (st, _) = raw(addr, &req(r#"{"message":"hi"}"#, None)).await;
        assert_eq!(st, 401);
        let (st, _) = raw(addr, &req(r#"{"message":"hi"}"#, Some("dt_whk_wrong"))).await;
        assert_eq!(st, 401);
        let (st, b) = raw(
            addr,
            &req(
                r#"{"message":"hi","wait":true,"sessionKey":"hook:t1"}"#,
                Some(&m.token),
            ),
        )
        .await;
        assert_eq!(st, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["text"], "echo: hi");
        assert_eq!(v["sessionKey"], "hook:t1");
        // Validation.
        for (body, code) in [
            ("not json", 400),
            (r#"{"message":""}"#, 400),
            (r#"{"message":"x","sessionKey":"bad"}"#, 400),
            (r#"{"message":"x","agent":"other"}"#, 409),
        ] {
            let (st, _) = raw(addr, &req(body, Some(&m.token))).await;
            assert_eq!(st, code, "{body}");
        }
        // Status read.
        let (st, b) = raw(addr, &format!("GET /hooks/agent/status?sessionKey=hook:t1 HTTP/1.1\r\nAuthorization: Bearer {}\r\n\r\n", m.token)).await;
        assert_eq!(st, 200, "{b}");
        assert!(b.contains("completed"));
        let (st, _) = raw(
            addr,
            "GET /hooks/agent/status?sessionKey=hook:t1 HTTP/1.1\r\n\r\n",
        )
        .await;
        assert_eq!(st, 401);
        // Another source cannot read it.
        let other = store.create("other", "", false).unwrap();
        let (st, _) = raw(addr, &format!("GET /hooks/agent/status?sessionKey=hook:t1 HTTP/1.1\r\nAuthorization: Bearer {}\r\n\r\n", other.token)).await;
        assert_eq!(st, 404);
        assert!(s.runs().all().iter().any(|r| r.outcome == "unauthorized"));
    }

    #[tokio::test]
    async fn disabled_agent_conflict_and_signature_required() {
        let d = tempfile::tempdir().unwrap();
        let (s, store) = svc(d.path(), EchoRunner::new(false), WebhookCfg::default());
        let m = store.create("sig", "reviewer", true).unwrap();
        let (addr, _stop) = start(Arc::new(mount(Router::new(), &s))).await;
        let body = r#"{"message":"hi","wait":true}"#;
        // Missing signature.
        let (st, b) = raw(addr, &req(body, Some(&m.token))).await;
        assert_eq!(st, 401);
        assert!(b.contains(SIG_MISSING));
        // Correct signature, but wrong body agent.
        let sign = |body: &str| {
            let ts = now_secs().to_string();
            let sig = sign_payload(m.signing_secret.as_ref().unwrap(), &ts, body.as_bytes());
            format!(
                "POST /hooks/agent HTTP/1.1\r\nAuthorization: Bearer {}\r\nX-DevTeam-Timestamp: {ts}\r\nX-DevTeam-Signature: {sig}\r\nContent-Length: {}\r\n\r\n{body}",
                m.token, body.len()
            )
        };
        let conflict = r#"{"message":"hi","agent":"someone-else"}"#;
        let (st, b) = raw(addr, &sign(conflict)).await;
        assert_eq!(st, 409, "{b}");
        let ok = sign(body);
        let (st, b) = raw(addr, &ok).await;
        assert_eq!(st, 200, "{b}");
        // Replaying the identical signed request is refused.
        let (st, b) = raw(addr, &ok).await;
        assert_eq!(st, 401);
        assert!(b.contains(SIG_REPLAY));
        // Paused source.
        store.set_enabled(&m.entry.id, false).unwrap();
        let (st, _) = raw(addr, &sign(body)).await;
        assert_eq!(st, 503);
    }

    #[tokio::test]
    async fn capacity_gate_and_throttle() {
        let d = tempfile::tempdir().unwrap();
        let runner = EchoRunner::new(true);
        let (s, store) = svc(
            d.path(),
            runner.clone(),
            WebhookCfg {
                max_concurrency: 1,
                ..Default::default()
            },
        );
        let m = store.create("ci", "", false).unwrap();
        let (addr, _stop) = start(Arc::new(mount(Router::new(), &s))).await;
        let (st, _) = raw(addr, &req(r#"{"message":"long"}"#, Some(&m.token))).await;
        assert_eq!(st, 202);
        while runner.started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let (st, b) = raw(addr, &req(r#"{"message":"two"}"#, Some(&m.token))).await;
        assert_eq!(st, 503, "{b}");
        // Ten bad tokens from one peer trips the throttle, even for a correct token afterwards.
        for _ in 0..10 {
            let (st, _) = raw(addr, &req("{}", Some("dt_whk_bad"))).await;
            assert_eq!(st, 401);
        }
        let (st, _) = raw(addr, &req(r#"{"message":"x"}"#, Some(&m.token))).await;
        assert_eq!(st, 429);
    }

    #[tokio::test]
    async fn callback_delivery_signed_and_host_allowlisted() {
        use std::sync::Mutex as M;
        // Mock callback receiver on localhost.
        struct Sink(Arc<M<Vec<(String, String, String)>>>);
        #[async_trait]
        impl Handler for Sink {
            async fn handle(&self, r: Request) -> Response {
                self.0.lock().unwrap().push((
                    r.body_str().to_string(),
                    r.header("x-devteam-timestamp").unwrap_or("").to_string(),
                    r.header("x-devteam-signature").unwrap_or("").to_string(),
                ));
                Response::empty(204)
            }
        }
        let got = Arc::new(M::new(vec![]));
        let (sink, _s1) = start(Arc::new(Router::new().route(
            "POST",
            "/cb",
            Arc::new(Sink(got.clone())),
        )))
        .await;

        let d = tempfile::tempdir().unwrap();
        let cfg = WebhookCfg {
            callback_hosts: vec!["127.0.0.1".into()],
            ..Default::default()
        };
        let (s, store) = svc(d.path(), EchoRunner::new(false), cfg);
        let m = store.create("sig", "", true).unwrap();
        let (addr, _stop) = start(Arc::new(mount(Router::new(), &s))).await;
        let send = |body: String| {
            let ts = now_secs().to_string();
            let sig = sign_payload(m.signing_secret.as_ref().unwrap(), &ts, body.as_bytes());
            format!(
                "POST /hooks/agent HTTP/1.1\r\nAuthorization: Bearer {}\r\nX-DevTeam-Timestamp: {ts}\r\nX-DevTeam-Signature: {sig}\r\nContent-Length: {}\r\n\r\n{body}",
                m.token, body.len()
            )
        };
        // Callback to a host outside the allowlist is refused.
        let (st, b) = raw(
            addr,
            &send(r#"{"message":"x","callbackUrl":"http://evil.example/cb"}"#.into()),
        )
        .await;
        assert_eq!((st, b.contains("callback_not_allowed")), (400, true));
        let url = format!("http://{sink}/cb");
        let (st, _) = raw(
            addr,
            &send(format!(r#"{{"message":"ping","callbackUrl":"{url}"}}"#)),
        )
        .await;
        assert_eq!(st, 202);
        for _ in 0..200 {
            if !got.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let g = got.lock().unwrap();
        assert_eq!(g.len(), 1);
        let v: Value = serde_json::from_str(&g[0].0).unwrap();
        assert_eq!(v["text"], "echo: ping");
        // The receiver can verify the outbound signature with the shared secret.
        let want = sign_payload(
            m.signing_secret.as_ref().unwrap(),
            &g[0].1,
            g[0].0.as_bytes(),
        );
        assert_eq!(g[0].2, want);
    }
}
