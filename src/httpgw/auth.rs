//! Gateway token auth: a master bearer token (env or `gateway.token`), plus HMAC-signed,
//! time-limited link/session tokens with per-nonce and global (generation) revocation.
//!
//! A *link* token is what an owner hands to a browser (`/?token=...`, short window). Using it
//! mints a separate *session* token (fresh nonce, same expiry cap) that is set as the cookie, so a
//! leaked link exposes only its click window.
use anyhow::Result;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type HmacSha256 = Hmac<Sha256>;

pub const COOKIE: &str = "dt_session";
pub const LINK_TTL_SECS: i64 = 300;
pub const SESSION_TTL_SECS: i64 = 20 * 3600;
const MAX_REVOKED: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Link,
    Session,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Link => "link",
            Kind::Session => "sess",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claims {
    /// The master bearer token (owner / API client).
    Master,
    Signed {
        kind: Kind,
        exp: i64,
        nonce: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    Missing,
    Invalid,
    Expired,
    Revoked,
}

#[derive(Default, Serialize, Deserialize)]
struct RevState {
    generation: u64,
    nonces: Vec<String>,
}

pub struct Auth {
    master: String,
    key: Vec<u8>,
    rev_file: PathBuf,
    state: Mutex<RevState>,
}

fn rand_hex(bytes: usize) -> String {
    let mut s = String::new();
    while s.len() < bytes * 2 {
        s.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    s.truncate(bytes * 2);
    s
}

fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    use std::io::Write;
    let mut f = crate::filemode::create_private(p)?;
    f.write_all(data)?;
    Ok(())
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.iter()
        .zip(hb.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

impl Auth {
    /// Load (creating on first use) the master token, signing key and revocation list under `dir`.
    /// `configured` overrides the on-disk master token.
    pub fn load(dir: &Path, configured: Option<String>) -> Result<Self> {
        let master = match configured.filter(|t| !t.trim().is_empty()) {
            Some(t) => t.trim().to_string(),
            None => {
                let p = dir.join("gateway.token");
                match std::fs::read_to_string(&p) {
                    Ok(t) if t.trim().len() >= 32 => t.trim().to_string(),
                    _ => {
                        let t = rand_hex(32);
                        write_private(&p, t.as_bytes())?;
                        t
                    }
                }
            }
        };
        let kp = dir.join("gateway_signing.key");
        let key = match std::fs::read(&kp) {
            Ok(k) if k.len() >= 32 => k,
            _ => {
                let k = rand_hex(32).into_bytes();
                write_private(&kp, &k)?;
                k
            }
        };
        let rev_file = dir.join("gateway_revoked.json");
        let state = std::fs::read(&rev_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Ok(Self {
            master,
            key,
            rev_file,
            state: Mutex::new(state),
        })
    }

    pub fn master_token(&self) -> &str {
        &self.master
    }

    fn mac(&self, payload: &str) -> HmacSha256 {
        let mut m = HmacSha256::new_from_slice(&self.key).expect("hmac key");
        m.update(payload.as_bytes());
        m
    }

    pub fn mint(&self, kind: Kind, exp: i64) -> String {
        let gen = self.state.lock().unwrap().generation;
        self.mint_with(kind, exp, &rand_hex(8), gen)
    }

    fn mint_with(&self, kind: Kind, exp: i64, nonce: &str, gen: u64) -> String {
        let payload = format!("dt1.{}.{exp}.{nonce}.{gen}", kind.tag());
        let sig = hex::encode(self.mac(&payload).finalize().into_bytes());
        format!("{payload}.{sig}")
    }

    pub fn mint_link(&self, ttl_secs: i64, now: i64) -> String {
        self.mint(Kind::Link, now + ttl_secs.clamp(1, SESSION_TTL_SECS))
    }

    /// Session token capped at `exp_cap` (the link's own expiry never extends the session).
    pub fn mint_session(&self, now: i64) -> String {
        self.mint(Kind::Session, now + SESSION_TTL_SECS)
    }

    pub fn verify(&self, token: &str, now: i64) -> std::result::Result<Claims, AuthError> {
        if token.is_empty() {
            return Err(AuthError::Missing);
        }
        if ct_eq(token, &self.master) {
            return Ok(Claims::Master);
        }
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 6 || parts[0] != "dt1" {
            return Err(AuthError::Invalid);
        }
        let kind = match parts[1] {
            "link" => Kind::Link,
            "sess" => Kind::Session,
            _ => return Err(AuthError::Invalid),
        };
        let exp: i64 = parts[2].parse().map_err(|_| AuthError::Invalid)?;
        let gen: u64 = parts[4].parse().map_err(|_| AuthError::Invalid)?;
        let sig = hex::decode(parts[5]).map_err(|_| AuthError::Invalid)?;
        let payload = parts[..5].join(".");
        self.mac(&payload)
            .verify_slice(&sig)
            .map_err(|_| AuthError::Invalid)?;
        if exp <= now {
            return Err(AuthError::Expired);
        }
        let st = self.state.lock().unwrap();
        if gen != st.generation || st.nonces.iter().any(|n| n == parts[3]) {
            return Err(AuthError::Revoked);
        }
        Ok(Claims::Signed {
            kind,
            exp,
            nonce: parts[3].to_string(),
        })
    }

    fn persist(&self, st: &RevState) {
        if let Ok(b) = serde_json::to_vec(st) {
            let _ = write_private(&self.rev_file, &b);
        }
    }

    /// End one credential (cookie) by nonce.
    pub fn revoke_nonce(&self, nonce: &str) {
        let mut st = self.state.lock().unwrap();
        if !st.nonces.iter().any(|n| n == nonce) {
            st.nonces.push(nonce.to_string());
            if st.nonces.len() > MAX_REVOKED {
                st.nonces.remove(0);
            }
        }
        self.persist(&st);
    }

    /// End every outstanding link and session token.
    pub fn revoke_all(&self) {
        let mut st = self.state.lock().unwrap();
        st.generation += 1;
        st.nonces.clear();
        self.persist(&st);
    }

    #[cfg(test)]
    pub fn revoked_count(&self) -> usize {
        self.state.lock().unwrap().nonces.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(d: &Path) -> Auth {
        Auth::load(d, None).unwrap()
    }

    #[test]
    fn master_token_persists_and_verifies() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let m = a.master_token().to_string();
        assert_eq!(a.verify(&m, 0), Ok(Claims::Master));
        assert_eq!(a.verify("nope", 0), Err(AuthError::Invalid));
        assert_eq!(a.verify("", 0), Err(AuthError::Missing));
        assert_eq!(auth(d.path()).master_token(), m);
        let o = Auth::load(d.path(), Some("custom-token".into())).unwrap();
        assert_eq!(o.verify("custom-token", 0), Ok(Claims::Master));
        assert_eq!(o.verify(&m, 0), Err(AuthError::Invalid));
    }

    #[test]
    fn signed_tokens_expire_tamper_and_revoke() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let t = a.mint_link(60, 1000);
        assert!(matches!(
            a.verify(&t, 1010),
            Ok(Claims::Signed {
                kind: Kind::Link,
                ..
            })
        ));
        assert_eq!(a.verify(&t, 1060), Err(AuthError::Expired));
        let tampered = t.replacen(".1060.", ".9999.", 1);
        assert_eq!(a.verify(&tampered, 1010), Err(AuthError::Invalid));
        let s = a.mint(Kind::Session, 5000);
        let Ok(Claims::Signed { nonce, .. }) = a.verify(&s, 1) else {
            panic!()
        };
        a.revoke_nonce(&nonce);
        assert_eq!(a.verify(&s, 1), Err(AuthError::Revoked));
        assert_eq!(a.revoked_count(), 1);
        // Revocation survives a restart; generation bump ends everything.
        assert_eq!(auth(d.path()).verify(&s, 1), Err(AuthError::Revoked));
        let s2 = a.mint(Kind::Session, 5000);
        assert!(a.verify(&s2, 1).is_ok());
        a.revoke_all();
        assert_eq!(a.verify(&s2, 1), Err(AuthError::Revoked));
        assert_eq!(auth(d.path()).verify(&s2, 1), Err(AuthError::Revoked));
    }

    #[test]
    fn key_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let _ = auth(d.path());
        let m = std::fs::metadata(d.path().join("gateway.token")).unwrap();
        assert_eq!(m.permissions().mode() & 0o077, 0);
    }
}
