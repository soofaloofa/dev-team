//! Central policy distribution and policy authenticity (KiroCrew `governance.md`: Central
//! distribution, Policy authenticity).
//!
//! * A policy document is fetched from `DEV_TEAM_POLICY_URL` (or `[distribution] source` of a
//!   local tier), validated, and cached atomically under `<home>/policy-cache/` as the last known
//!   good copy. The cache is served when the network fails.
//! * The fetched document is the authority layer: local tiers are intersected with it, so it can
//!   only tighten.
//! * `[identity] issuer, signature` is a detached signature over the canonical document (sorted
//!   keys, compact JSON, signature removed): `ed25519:<base64>` verified with a trusted public key,
//!   or `hmac-sha256:<hex>` verified with a shared secret. Trust keys come from a trust file.
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_REFRESH_SECS: u64 = 300;
const MAX_POLICY_BYTES: usize = 1 << 20;

/// `[distribution]`: where the central document lives and what to do when it is unreachable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DistSpec {
    pub source: Option<String>,
    /// `fail_closed` (default) | `degrade`.
    pub on_unavailable: Option<String>,
    pub refresh_secs: Option<u64>,
}

/// `[identity]`: who issued the document and the detached signature over it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentitySpec {
    pub issuer: Option<String>,
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnUnavailable {
    FailClosed,
    Degrade,
}

impl OnUnavailable {
    pub fn parse(s: Option<&str>) -> Result<Self> {
        match s.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("fail_closed") | Some("fail-closed") => Ok(Self::FailClosed),
            Some("degrade") => Ok(Self::Degrade),
            Some(o) => {
                bail!("distribution.on_unavailable must be fail_closed or degrade, not `{o}`")
            }
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FailClosed => "fail_closed",
            Self::Degrade => "degrade",
        }
    }
}

// ------------------------------------------------------------------ signatures

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum SigState {
    Unsigned,
    /// Signature checked against a trusted key of this issuer.
    Verified(String),
    /// A signature is present but no trusted key exists for the issuer (so nothing was checked).
    Unverified(String),
}

impl SigState {
    pub fn label(&self) -> String {
        match self {
            Self::Unsigned => "unsigned".into(),
            Self::Verified(i) => format!("signed and verified ({i})"),
            Self::Unverified(why) => format!("signed but UNVERIFIED ({why})"),
        }
    }
    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Verified(_))
    }
}

/// Trusted issuers: `[issuers.<name>] ed25519_public_key = "<base64>"` and/or `hmac_secret`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TrustFile {
    pub issuers: BTreeMap<String, Issuer>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Issuer {
    pub ed25519_public_key: Option<String>,
    pub hmac_secret: Option<String>,
}

impl TrustFile {
    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|e| anyhow!("{e}"))
    }

    /// Root-owned `/etc/dev-team/trust.toml`, `DEV_TEAM_POLICY_TRUST`, then `<home>/policy-trust.toml`.
    /// Later files add issuers but never replace one an earlier (more trusted) file defined.
    pub fn load_default() -> Self {
        let mut paths = vec![crate::governance::system_policy_path().with_file_name("trust.toml")];
        if let Some(p) = std::env::var_os("DEV_TEAM_POLICY_TRUST").filter(|v| !v.is_empty()) {
            paths.push(PathBuf::from(p));
        }
        paths.push(crate::paths::home().join("policy-trust.toml"));
        Self::load_from(&paths, true)
    }

    /// Merge trust files in order. With `require_root`, every file must pass the root-owned,
    /// non-writable check, so nothing the agent's account can write adds an issuer.
    pub fn load_from(paths: &[PathBuf], require_root: bool) -> Self {
        let mut out = TrustFile::default();
        for p in paths {
            let Ok(text) = std::fs::read_to_string(p) else {
                continue;
            };
            if crate::governance::check_trust(p, require_root).is_err() {
                continue;
            }
            if let Ok(t) = TrustFile::parse(&text) {
                for (k, v) in t.issuers {
                    out.issuers.entry(k).or_insert(v);
                }
            }
        }
        out
    }
}

fn canon_value(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                canon_value(&m[*k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canon_value(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
    }
}

/// Canonical form the signature covers: the parsed document with `identity.signature` removed,
/// keys sorted, compact JSON.
pub fn canonical(text: &str) -> Result<String> {
    let t: toml::Value =
        toml::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| anyhow!("{e}"))?;
    let mut j = serde_json::to_value(t)?;
    if let Some(id) = j.get_mut("identity").and_then(Value::as_object_mut) {
        id.remove("signature");
        if id.is_empty() {
            j.as_object_mut().map(|m| m.remove("identity"));
        }
    }
    let mut s = String::new();
    canon_value(&j, &mut s);
    Ok(s)
}

/// Sign a document with a shared secret (used by tests and `governance` tooling).
pub fn hmac_signature(secret: &str, text: &str) -> Result<String> {
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|e| anyhow!("{e}"))?;
    m.update(canonical(text)?.as_bytes());
    Ok(format!(
        "hmac-sha256:{}",
        hex::encode(m.finalize().into_bytes())
    ))
}

/// Verify the detached signature of `text`. A present-but-wrong signature is an error; a
/// signature nobody trusts is `Unverified`.
pub fn verify(text: &str, spec: &crate::governance::Spec, trust: &TrustFile) -> Result<SigState> {
    let Some(sig) = spec.identity.signature.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(SigState::Unsigned);
    };
    let issuer = spec.identity.issuer.clone().unwrap_or_default();
    let Some(key) = trust.issuers.get(&issuer) else {
        return Ok(SigState::Unverified(format!(
            "no trusted key for issuer `{issuer}`"
        )));
    };
    let body = canonical(text)?;
    let (alg, data) = sig.split_once(':').ok_or_else(|| {
        anyhow!("identity.signature must look like `ed25519:<base64>` or `hmac-sha256:<hex>`")
    })?;
    match alg {
        "ed25519" => {
            let pk = key
                .ed25519_public_key
                .as_deref()
                .ok_or_else(|| anyhow!("issuer `{issuer}` has no ed25519 public key"))?;
            let pk = base64::engine::general_purpose::STANDARD
                .decode(pk.trim())
                .context("trust public key is not base64")?;
            let sig = base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .context("signature is not base64")?;
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pk)
                .verify(body.as_bytes(), &sig)
                .map_err(|_| {
                    anyhow!("policy signature does not verify against issuer `{issuer}`")
                })?;
        }
        "hmac-sha256" => {
            let secret = key
                .hmac_secret
                .as_deref()
                .ok_or_else(|| anyhow!("issuer `{issuer}` has no shared secret"))?;
            let want = hex::decode(data.trim()).context("signature is not hex")?;
            let mut m =
                Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|e| anyhow!("{e}"))?;
            m.update(body.as_bytes());
            m.verify_slice(&want).map_err(|_| {
                anyhow!("policy signature does not verify against issuer `{issuer}`")
            })?;
        }
        o => bail!("unknown signature algorithm `{o}`"),
    }
    Ok(SigState::Verified(issuer))
}

// ------------------------------------------------------------------ cache + fetch

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meta {
    pub url: String,
    pub fetched_at: u64,
    #[serde(default)]
    pub etag: Option<String>,
    pub sha256: String,
}

pub fn cache_dir(home: &Path) -> PathBuf {
    home.join("policy-cache")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The cached document for `url`, if any (a cache from another source is ignored).
pub fn read_cache(dir: &Path, url: &str) -> Option<(String, Meta)> {
    let meta: Meta = serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()?;
    if meta.url != url {
        return None;
    }
    let text = std::fs::read_to_string(dir.join("policy.toml")).ok()?;
    (hex::encode(Sha256::digest(text.as_bytes())) == meta.sha256).then_some((text, meta))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    /// New document stored.
    Updated { bytes: usize, sha256: String },
    /// Server said 304; cache timestamp refreshed.
    NotModified,
    /// Cache younger than the refresh interval and `--force` not given.
    Fresh,
}

/// Fetch, validate and atomically cache the central document. `check` validates the parsed text
/// (compile, signature, requirements) and must reject anything unusable before the cache is touched.
pub async fn fetch(
    url: &str,
    dir: &Path,
    force: bool,
    refresh_secs: u64,
    check: &(dyn Fn(&str) -> Result<()> + Sync),
) -> Result<FetchOutcome> {
    let u = reqwest::Url::parse(url).map_err(|e| anyhow!("bad policy url: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        bail!("policy url must be http(s)");
    }
    let cached = read_cache(dir, url);
    if let (false, Some((_, m))) = (force, &cached) {
        if now().saturating_sub(m.fetched_at) < refresh_secs {
            return Ok(FetchOutcome::Fresh);
        }
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()?;
    let mut req = client.get(u);
    if let (false, Some((_, m))) = (force, &cached) {
        if let Some(e) = &m.etag {
            req = req.header("If-None-Match", e);
        }
    }
    let resp = req.send().await.context("fetch policy")?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        if let Some((text, mut m)) = cached {
            m.fetched_at = now();
            write_cache(dir, &text, &m)?;
            return Ok(FetchOutcome::NotModified);
        }
    }
    if !status.is_success() {
        bail!("policy server answered {status}");
    }
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = resp.bytes().await.context("read policy body")?;
    if body.len() > MAX_POLICY_BYTES {
        bail!("policy document exceeds {MAX_POLICY_BYTES} bytes");
    }
    let text = String::from_utf8(body.to_vec()).context("policy is not UTF-8")?;
    check(&text)?;
    let meta = Meta {
        url: url.to_string(),
        fetched_at: now(),
        etag,
        sha256: hex::encode(Sha256::digest(text.as_bytes())),
    };
    write_cache(dir, &text, &meta)?;
    Ok(FetchOutcome::Updated {
        bytes: text.len(),
        sha256: meta.sha256,
    })
}

fn write_cache(dir: &Path, text: &str, meta: &Meta) -> Result<()> {
    crate::filemode::write_private_atomic(&dir.join("policy.toml"), text.as_bytes())?;
    crate::filemode::write_private_atomic(
        &dir.join("meta.json"),
        &serde_json::to_vec_pretty(meta)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_ignores_key_order_and_signature() {
        let a = "[approval]\nmin=\"ask\"\n[identity]\nissuer=\"x\"\nsignature=\"hmac-sha256:00\"\n";
        let b = "[identity]\nissuer=\"x\"\n[approval]\nmin=\"ask\"\n";
        assert_eq!(canonical(a).unwrap(), canonical(b).unwrap());
    }

    #[test]
    fn hmac_and_ed25519_verify_and_reject_tampering() {
        let body = "[approval]\nmin=\"ask\"\n[identity]\nissuer=\"acme\"\n";
        let sig = hmac_signature("s3cret", body).unwrap();
        let doc = format!("{body}signature=\"{sig}\"\n");
        let spec = crate::governance::Spec::parse(&doc).unwrap();
        let trust = TrustFile::parse("[issuers.acme]\nhmac_secret=\"s3cret\"\n").unwrap();
        assert!(verify(&doc, &spec, &trust).unwrap().is_verified());
        let tampered = doc.replace("ask", "auto");
        let spec2 = crate::governance::Spec::parse(&tampered).unwrap();
        assert!(verify(&tampered, &spec2, &trust).is_err());
        assert!(matches!(
            verify(&doc, &spec, &TrustFile::default()).unwrap(),
            SigState::Unverified(_)
        ));

        use ring::signature::KeyPair;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD;
        let ebody = "[approval]\nmin=\"ask\"\n[identity]\nissuer=\"ed\"\n";
        let esig = b64.encode(kp.sign(canonical(ebody).unwrap().as_bytes()).as_ref());
        let edoc = format!("{ebody}signature=\"ed25519:{esig}\"\n");
        let espec = crate::governance::Spec::parse(&edoc).unwrap();
        let etrust = TrustFile::parse(&format!(
            "[issuers.ed]\ned25519_public_key=\"{}\"\n",
            b64.encode(kp.public_key().as_ref())
        ))
        .unwrap();
        assert!(verify(&edoc, &espec, &etrust).unwrap().is_verified());
        let bad = edoc.replace("ask", "auto");
        let bspec = crate::governance::Spec::parse(&bad).unwrap();
        assert!(verify(&bad, &bspec, &etrust).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn user_writable_trust_files_add_no_issuers() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("policy-trust.toml");
        std::fs::write(&p, "[issuers.mine]\nhmac_secret=\"x\"\n").unwrap();
        let t = TrustFile::load_from(std::slice::from_ref(&p), true);
        assert!(t.issuers.is_empty());
        let t = TrustFile::load_from(&[p], false);
        assert!(t.issuers.contains_key("mine"));
    }
}
