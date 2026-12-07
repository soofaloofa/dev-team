//! Gateway token auth: a master bearer token (env or `gateway.token`), plus HMAC-signed,
//! time-limited link / session / refresh tokens.
//!
//! A *link* token is what an owner hands to a browser (`/?token=...`, short window). Using it
//! mints a separate *session* token (the access cookie) and, unless the link carries `no_refresh`,
//! a paired *refresh* token that rotates the pair before the access cookie lapses.
//!
//! Every signed token carries structured ids in its nonce: `family_id_peer_flags_chain`.
//! * `family`: the link that started the credential family; revoking it ends the link, every
//!   session and every refresh token minted from it (`dev-team logout --link`).
//! * `peer`: a short tag of the client address the session was pinned to at exchange time.
//! * `chain`: the refresh chain a session/refresh token belongs to; refresh tokens rotate with a
//!   single chain-head grace entry, and replay of any older jti revokes the whole chain.
//!
//! Revocation (generation, nonces, families, chains) lives in a shared JSON file that is re-read
//! whenever its mtime changes, so the CLI can log sessions out of a running gateway.
use anyhow::Result;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

type HmacSha256 = Hmac<Sha256>;

pub const COOKIE: &str = "dt_session";
pub const REFRESH_COOKIE: &str = "dt_refresh";
/// Path the refresh cookie is restricted to (it reaches refresh, me and logout only).
pub const REFRESH_PATH: &str = "/api/auth";
pub const LINK_TTL_SECS: i64 = 300;
pub const SESSION_TTL_SECS: i64 = 20 * 3600;
pub const REFRESH_TTL_SECS: i64 = 30 * 24 * 3600;
/// A replay of the just-consumed (chain head) refresh jti from the same address within this
/// window is a benign double-fire and re-serves the live replacement pair.
pub const REFRESH_GRACE_SECS: i64 = 60;
/// `POST /api/auth/refresh` calls allowed per address per window.
pub const REFRESH_RATE_LIMIT: u32 = 10;
pub const REFRESH_RATE_WINDOW_SECS: i64 = 60;
/// Hard cap on tracked rate buckets: past it a previously unseen address is denied (fail closed).
pub const MAX_RATE_BUCKETS: usize = 1024;
const MAX_REVOKED: usize = 4096;
const MAX_CHAINS: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Link,
    Session,
    Refresh,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Link => "link",
            Kind::Session => "sess",
            Kind::Refresh => "ref",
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
        family: String,
        id: String,
        /// Peer tag the credential is pinned to (`-` when unpinned).
        peer: String,
        no_refresh: bool,
        /// Refresh chain id (`-` when none).
        chain: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    Missing,
    Invalid,
    Expired,
    Revoked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshError {
    Missing,
    Invalid,
    Expired,
    Revoked,
    /// A consumed jti other than the chain head (or the head outside its grace): chain revoked.
    Reused,
    PeerMismatch,
    /// The rotation could not be persisted; fails closed.
    Unavailable,
}

impl RefreshError {
    pub fn code(self) -> &'static str {
        match self {
            RefreshError::Missing => "no_refresh_token",
            RefreshError::Invalid => "invalid_refresh_token",
            RefreshError::Expired => "refresh_expired",
            RefreshError::Revoked => "refresh_revoked",
            RefreshError::Reused => "refresh_reused",
            RefreshError::PeerMismatch => "peer_mismatch",
            RefreshError::Unavailable => "refresh_state_unavailable",
        }
    }
}

/// A freshly minted access + refresh pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub session: String,
    pub refresh: Option<String>,
}

#[derive(Default, Serialize, Deserialize, Clone)]
struct RevState {
    generation: u64,
    nonces: Vec<String>,
    #[serde(default)]
    families: Vec<String>,
    #[serde(default)]
    chains: Vec<String>,
}

struct RevInner {
    st: RevState,
    sig: Option<(SystemTime, u64)>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Prev {
    jti: String,
    ip: String,
    at: i64,
    session: String,
    refresh: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct ChainEntry {
    id: String,
    head: String,
    prev: Option<Prev>,
}

struct Rates {
    map: HashMap<String, (i64, u32)>,
}

pub struct Auth {
    master: String,
    key: Vec<u8>,
    rev_file: PathBuf,
    chains_file: PathBuf,
    state: Mutex<RevInner>,
    chains: Mutex<Vec<ChainEntry>>,
    rates: Mutex<Rates>,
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

/// Write via a private temp file and rename so a concurrent reader never sees a torn file.
fn write_private_atomic(p: &Path, data: &[u8]) -> Result<()> {
    let mut name = p.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".tmp{}", rand_hex(4)));
    let tmp = p.with_file_name(name);
    write_private(&tmp, data)?;
    std::fs::rename(&tmp, p).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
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

/// Short tag of a client address, embedded in the credential's nonce.
pub fn peer_tag(ip: &str) -> String {
    if ip.is_empty() {
        return "-".into();
    }
    let h = Sha256::digest(format!("dt-peer:{ip}").as_bytes());
    hex::encode(&h[..4])
}

fn sig_of(p: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

struct Ids {
    family: String,
    id: String,
    peer: String,
    no_refresh: bool,
    chain: String,
}

fn parse_nonce(n: &str) -> Option<Ids> {
    let p: Vec<&str> = n.split('_').collect();
    if p.len() != 5 || p.iter().any(|x| x.is_empty()) {
        return None;
    }
    Some(Ids {
        family: p[0].into(),
        id: p[1].into(),
        peer: p[2].into(),
        no_refresh: p[3] == "n",
        chain: p[4].into(),
    })
}

fn make_nonce(family: &str, id: &str, peer: &str, no_refresh: bool, chain: &str) -> String {
    format!(
        "{family}_{id}_{peer}_{}_{chain}",
        if no_refresh { "n" } else { "r" }
    )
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
        let st: RevState = std::fs::read(&rev_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let chains_file = dir.join("gateway_refresh_chains.json");
        let chains: Vec<ChainEntry> = std::fs::read(&chains_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let sig = sig_of(&rev_file);
        Ok(Self {
            master,
            key,
            rev_file,
            chains_file,
            state: Mutex::new(RevInner { st, sig }),
            chains: Mutex::new(chains),
            rates: Mutex::new(Rates {
                map: HashMap::new(),
            }),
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

    /// Re-read the shared revocation file when another process (the CLI) changed it.
    fn sync(&self, inner: &mut RevInner) {
        let now_sig = sig_of(&self.rev_file);
        if now_sig != inner.sig {
            if let Some(st) = std::fs::read(&self.rev_file)
                .ok()
                .and_then(|b| serde_json::from_slice::<RevState>(&b).ok())
            {
                inner.st = st;
            }
            inner.sig = now_sig;
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RevInner> {
        let mut g = self.state.lock().unwrap();
        self.sync(&mut g);
        g
    }

    fn persist(&self, inner: &mut RevInner) -> bool {
        let ok = serde_json::to_vec(&inner.st)
            .ok()
            .map(|b| write_private_atomic(&self.rev_file, &b).is_ok())
            .unwrap_or(false);
        inner.sig = sig_of(&self.rev_file);
        ok
    }

    fn persist_chains(&self, chains: &[ChainEntry]) -> bool {
        serde_json::to_vec(chains)
            .ok()
            .map(|b| write_private_atomic(&self.chains_file, &b).is_ok())
            .unwrap_or(false)
    }

    fn sign(&self, kind: Kind, exp: i64, nonce: &str, gen: u64) -> String {
        let payload = format!("dt1.{}.{exp}.{nonce}.{gen}", kind.tag());
        let sig = hex::encode(self.mac(&payload).finalize().into_bytes());
        format!("{payload}.{sig}")
    }

    fn generation(&self) -> u64 {
        self.lock_state().st.generation
    }

    /// Mint a standalone token of `kind` (fresh family, unpinned, no chain).
    pub fn mint(&self, kind: Kind, exp: i64) -> String {
        let fam = rand_hex(8);
        let nonce = make_nonce(&fam, &fam, "-", false, "-");
        self.sign(kind, exp, &nonce, self.generation())
    }

    pub fn mint_link(&self, ttl_secs: i64, now: i64) -> String {
        self.mint_link_opts(ttl_secs, now, false)
    }

    /// Link token; `no_refresh` makes its exchange issue an access cookie only.
    pub fn mint_link_opts(&self, ttl_secs: i64, now: i64, no_refresh: bool) -> String {
        let fam = rand_hex(8);
        let nonce = make_nonce(&fam, &fam, "-", no_refresh, "-");
        self.sign(
            Kind::Link,
            now + ttl_secs.clamp(1, SESSION_TTL_SECS),
            &nonce,
            self.generation(),
        )
    }

    /// Session token with a fresh family (no link behind it).
    pub fn mint_session(&self, now: i64) -> String {
        self.mint(Kind::Session, now + SESSION_TTL_SECS)
    }

    /// Exchange a verified link for an access cookie pinned to `peer` (a client address) and, unless
    /// the link is `no_refresh`, a refresh token starting a new chain.
    ///
    /// A link is single-use: its nonce is revoked (atomically, persisted) before anything is
    /// minted, so a leaked URL cannot be exchanged again, including by a concurrent request.
    pub fn exchange(&self, link: &Claims, peer: &str, now: i64) -> Option<Pair> {
        let Claims::Signed {
            kind: Kind::Link,
            family,
            no_refresh,
            nonce: link_nonce,
            ..
        } = link
        else {
            return None;
        };
        {
            let mut g = self.lock_state();
            if g.st.nonces.iter().any(|n| n == link_nonce) {
                return None;
            }
            g.st.nonces.push(link_nonce.clone());
            if g.st.nonces.len() > MAX_REVOKED {
                g.st.nonces.remove(0);
            }
            if !self.persist(&mut g) {
                // Fail closed: an unrecorded consumption would leave the link replayable.
                g.st.nonces.pop();
                return None;
            }
        }
        let gen = self.generation();
        let pt = peer_tag(peer);
        let sid = rand_hex(8);
        let chain = if *no_refresh {
            "-".to_string()
        } else {
            sid.clone()
        };
        let session = self.sign(
            Kind::Session,
            now + SESSION_TTL_SECS,
            &make_nonce(family, &sid, &pt, *no_refresh, &chain),
            gen,
        );
        let refresh = if *no_refresh {
            None
        } else {
            let jti = rand_hex(8);
            let tok = self.sign(
                Kind::Refresh,
                now + REFRESH_TTL_SECS,
                &make_nonce(family, &jti, &pt, false, &chain),
                gen,
            );
            let mut cs = self.chains.lock().unwrap();
            cs.push(ChainEntry {
                id: chain,
                head: jti,
                prev: None,
            });
            while cs.len() > MAX_CHAINS {
                cs.remove(0);
            }
            self.persist_chains(&cs);
            Some(tok)
        };
        Some(Pair { session, refresh })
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
            "ref" => Kind::Refresh,
            _ => return Err(AuthError::Invalid),
        };
        let exp: i64 = parts[2].parse().map_err(|_| AuthError::Invalid)?;
        let gen: u64 = parts[4].parse().map_err(|_| AuthError::Invalid)?;
        let sig = hex::decode(parts[5]).map_err(|_| AuthError::Invalid)?;
        let payload = parts[..5].join(".");
        self.mac(&payload)
            .verify_slice(&sig)
            .map_err(|_| AuthError::Invalid)?;
        let ids = parse_nonce(parts[3]).ok_or(AuthError::Invalid)?;
        if exp <= now {
            return Err(AuthError::Expired);
        }
        let g = self.lock_state();
        if gen != g.st.generation
            || g.st.nonces.iter().any(|n| n == parts[3])
            || g.st.families.iter().any(|f| f == &ids.family)
            || (ids.chain != "-" && g.st.chains.iter().any(|c| c == &ids.chain))
        {
            return Err(AuthError::Revoked);
        }
        Ok(Claims::Signed {
            kind,
            exp,
            nonce: parts[3].to_string(),
            family: ids.family,
            id: ids.id,
            peer: ids.peer,
            no_refresh: ids.no_refresh,
            chain: ids.chain,
        })
    }

    /// Rotate a refresh token: returns a new access + refresh pair. `ip` is the presenting client
    /// address. The chain head is replayable once, from the same address inside the grace window,
    /// and gets the already-minted replacement pair back; any other consumed jti revokes the chain.
    pub fn refresh(
        &self,
        token: &str,
        ip: &str,
        now: i64,
    ) -> std::result::Result<Pair, RefreshError> {
        if token.is_empty() {
            return Err(RefreshError::Missing);
        }
        let claims = match self.verify(token, now) {
            Ok(c) => c,
            Err(AuthError::Expired) => return Err(RefreshError::Expired),
            Err(AuthError::Revoked) => return Err(RefreshError::Revoked),
            Err(_) => return Err(RefreshError::Invalid),
        };
        let Claims::Signed {
            kind: Kind::Refresh,
            family,
            id: jti,
            peer,
            chain,
            ..
        } = claims
        else {
            return Err(RefreshError::Invalid);
        };
        let pt = peer_tag(ip);
        if peer != "-" && peer != pt {
            return Err(RefreshError::PeerMismatch);
        }
        let gen = self.generation();
        let mut cs = self.chains.lock().unwrap();
        let Some(idx) = cs.iter().position(|c| c.id == chain) else {
            return Err(RefreshError::Revoked);
        };
        if cs[idx].head == jti {
            let new_jti = rand_hex(8);
            let new_sid = rand_hex(8);
            let session = self.sign(
                Kind::Session,
                now + SESSION_TTL_SECS,
                &make_nonce(&family, &new_sid, &peer, false, &chain),
                gen,
            );
            let refresh = self.sign(
                Kind::Refresh,
                now + REFRESH_TTL_SECS,
                &make_nonce(&family, &new_jti, &peer, false, &chain),
                gen,
            );
            let before = cs[idx].clone();
            cs[idx].prev = Some(Prev {
                jti: jti.clone(),
                ip: ip.to_string(),
                at: now,
                session: session.clone(),
                refresh: refresh.clone(),
            });
            cs[idx].head = new_jti;
            if !self.persist_chains(&cs) {
                cs[idx] = before;
                return Err(RefreshError::Unavailable);
            }
            return Ok(Pair {
                session,
                refresh: Some(refresh),
            });
        }
        if let Some(p) = &cs[idx].prev {
            if p.jti == jti && p.ip == ip && now - p.at <= REFRESH_GRACE_SECS {
                return Ok(Pair {
                    session: p.session.clone(),
                    refresh: Some(p.refresh.clone()),
                });
            }
        }
        // A consumed jti that is not the grace-eligible head: theft signal, end the chain.
        cs.remove(idx);
        self.persist_chains(&cs);
        drop(cs);
        self.revoke_chain(&chain);
        Err(RefreshError::Reused)
    }

    /// True when a refresh token is currently good for rotation (me / cold-start probes).
    pub fn refresh_usable(&self, token: &str, now: i64) -> bool {
        match self.verify(token, now) {
            Ok(Claims::Signed {
                kind: Kind::Refresh,
                chain,
                ..
            }) => self.chains.lock().unwrap().iter().any(|c| c.id == chain),
            _ => false,
        }
    }

    /// Per-address refresh rate limit. Returns false when the call must be refused. The bucket
    /// map is capped: past `MAX_RATE_BUCKETS` live buckets a previously unseen address is denied
    /// rather than evicting a live bucket.
    pub fn rate_allow(&self, ip: &str, now: i64) -> bool {
        let mut r = self.rates.lock().unwrap();
        if let Some(b) = r.map.get_mut(ip) {
            if now - b.0 >= REFRESH_RATE_WINDOW_SECS {
                *b = (now, 1);
                return true;
            }
            if b.1 >= REFRESH_RATE_LIMIT {
                return false;
            }
            b.1 += 1;
            return true;
        }
        if r.map.len() >= MAX_RATE_BUCKETS {
            r.map.retain(|_, b| now - b.0 < REFRESH_RATE_WINDOW_SECS);
            if r.map.len() >= MAX_RATE_BUCKETS {
                return false;
            }
        }
        r.map.insert(ip.to_string(), (now, 1));
        true
    }

    #[cfg(test)]
    pub fn rate_buckets(&self) -> usize {
        self.rates.lock().unwrap().map.len()
    }

    /// End one credential (cookie) by nonce.
    pub fn revoke_nonce(&self, nonce: &str) {
        let mut g = self.lock_state();
        if !g.st.nonces.iter().any(|n| n == nonce) {
            g.st.nonces.push(nonce.to_string());
            if g.st.nonces.len() > MAX_REVOKED {
                g.st.nonces.remove(0);
            }
        }
        self.persist(&mut g);
    }

    /// End a whole credential family: its link, every session and refresh chain minted from it.
    pub fn revoke_family(&self, family: &str) {
        let mut g = self.lock_state();
        if !g.st.families.iter().any(|f| f == family) {
            g.st.families.push(family.to_string());
            if g.st.families.len() > MAX_REVOKED {
                g.st.families.remove(0);
            }
        }
        self.persist(&mut g);
    }

    /// End one refresh chain (and the access cookies minted along it).
    pub fn revoke_chain(&self, chain: &str) {
        if chain == "-" {
            return;
        }
        {
            let mut cs = self.chains.lock().unwrap();
            if let Some(i) = cs.iter().position(|c| c.id == chain) {
                cs.remove(i);
                self.persist_chains(&cs);
            }
        }
        let mut g = self.lock_state();
        if !g.st.chains.iter().any(|c| c == chain) {
            g.st.chains.push(chain.to_string());
            if g.st.chains.len() > MAX_REVOKED {
                g.st.chains.remove(0);
            }
        }
        self.persist(&mut g);
    }

    /// Log one session out: its nonce and its refresh chain.
    pub fn revoke_session(&self, c: &Claims) {
        if let Claims::Signed { nonce, chain, .. } = c {
            self.revoke_nonce(nonce);
            self.revoke_chain(chain);
        }
    }

    /// Family id of a token whose signature checks out, expired or not (for `logout --link`).
    pub fn family_of(&self, token: &str) -> Option<String> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 6 || parts[0] != "dt1" {
            return None;
        }
        let sig = hex::decode(parts[5]).ok()?;
        self.mac(&parts[..5].join(".")).verify_slice(&sig).ok()?;
        parse_nonce(parts[3]).map(|i| i.family)
    }

    /// End every outstanding link, session and refresh chain.
    pub fn revoke_all(&self) {
        {
            let mut cs = self.chains.lock().unwrap();
            cs.clear();
            self.persist_chains(&cs);
        }
        let mut g = self.lock_state();
        g.st.generation += 1;
        g.st.nonces.clear();
        g.st.families.clear();
        g.st.chains.clear();
        self.persist(&mut g);
    }

    #[cfg(test)]
    pub fn revoked_count(&self) -> usize {
        self.state.lock().unwrap().st.nonces.len()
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

    fn link(a: &Auth, now: i64, no_refresh: bool) -> Claims {
        let t = a.mint_link_opts(300, now, no_refresh);
        a.verify(&t, now).unwrap()
    }

    #[test]
    fn exchange_pins_peer_and_issues_a_chain() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let now = 1000;
        let p = a.exchange(&link(&a, now, false), "10.0.0.1", now).unwrap();
        let Ok(Claims::Signed {
            kind: Kind::Session,
            peer,
            chain,
            no_refresh,
            ..
        }) = a.verify(&p.session, now)
        else {
            panic!()
        };
        assert_eq!(peer, peer_tag("10.0.0.1"));
        assert_ne!(peer, peer_tag("10.0.0.2"));
        assert!(!no_refresh && chain != "-");
        let Ok(Claims::Signed {
            kind: Kind::Refresh,
            chain: rc,
            ..
        }) = a.verify(p.refresh.as_deref().unwrap(), now)
        else {
            panic!()
        };
        assert_eq!(rc, chain, "session and refresh share a chain");
        // no_refresh links never get a refresh token or a chain.
        let p2 = a.exchange(&link(&a, now, true), "10.0.0.1", now).unwrap();
        assert!(p2.refresh.is_none());
        let Ok(Claims::Signed { chain, .. }) = a.verify(&p2.session, now) else {
            panic!()
        };
        assert_eq!(chain, "-");
        // Only a link can be exchanged.
        let sess = a.verify(&p.session, now).unwrap();
        assert!(a.exchange(&sess, "10.0.0.1", now).is_none());
    }

    #[test]
    fn link_is_single_use() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let now = 1000;
        let t = a.mint_link(300, now);
        let l = a.verify(&t, now).unwrap();
        assert!(a.exchange(&l, "10.0.0.1", now).is_some());
        // Replay from another address, even with the already-verified claims.
        assert!(a.exchange(&l, "10.9.9.9", now).is_none());
        assert_eq!(a.verify(&t, now), Err(AuthError::Revoked));
        // The consumption survives a restart.
        assert_eq!(auth(d.path()).verify(&t, now), Err(AuthError::Revoked));
    }

    #[test]
    fn refresh_rotates_with_head_grace_and_reuse_revocation() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let now = 1000;
        let ip = "10.0.0.1";
        let p0 = a.exchange(&link(&a, now, false), ip, now).unwrap();
        let r0 = p0.refresh.clone().unwrap();
        let p1 = a.refresh(&r0, ip, now + 10).unwrap();
        assert_ne!(p1.session, p0.session);
        // Same head, same address, inside the grace window: the same replacement pair.
        assert_eq!(a.refresh(&r0, ip, now + 20).unwrap(), p1);
        // Outside the grace window, or from another address: reuse, chain revoked.
        let a2 = auth(d.path());
        let p0b = a2.exchange(&link(&a2, now, false), ip, now).unwrap();
        let r0b = p0b.refresh.clone().unwrap();
        a2.refresh(&r0b, ip, now + 10).unwrap();
        assert_eq!(
            a2.refresh(&r0b, ip, now + 10 + REFRESH_GRACE_SECS + 1),
            Err(RefreshError::Reused)
        );
        // The live head died with the chain.
        let live = a
            .refresh(p1.refresh.as_deref().unwrap(), ip, now + 30)
            .unwrap();
        let r2 = live.refresh.clone().unwrap();
        // r0 is now two rotations old: not the head, never graced.
        assert_eq!(a.refresh(&r0, ip, now + 31), Err(RefreshError::Reused));
        assert_eq!(a.refresh(&r2, ip, now + 32), Err(RefreshError::Revoked));
        assert_eq!(a.verify(&live.session, now + 32), Err(AuthError::Revoked));
        // A refresh from a different address than the pin is refused without burning the chain.
        let p = a.exchange(&link(&a, now, false), ip, now).unwrap();
        assert_eq!(
            a.refresh(p.refresh.as_deref().unwrap(), "10.9.9.9", now),
            Err(RefreshError::PeerMismatch)
        );
        assert!(a.refresh(p.refresh.as_deref().unwrap(), ip, now).is_ok());
        // Session tokens cannot refresh; garbage is invalid.
        assert_eq!(a.refresh(&p.session, ip, now), Err(RefreshError::Invalid));
        assert_eq!(a.refresh("", ip, now), Err(RefreshError::Missing));
        assert_eq!(a.refresh("nonsense", ip, now), Err(RefreshError::Invalid));
    }

    #[test]
    fn refresh_state_survives_a_restart_and_expires() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let now = 1000;
        let p = a.exchange(&link(&a, now, false), "1.1.1.1", now).unwrap();
        let r = p.refresh.unwrap();
        let b = auth(d.path());
        let q = b.refresh(&r, "1.1.1.1", now + 5).unwrap();
        // The consumed token is remembered by the restarted instance too.
        let c = auth(d.path());
        assert!(
            c.refresh(&r, "1.1.1.1", now + 6).is_ok(),
            "head grace persisted"
        );
        assert_eq!(
            c.refresh(
                &q.refresh.clone().unwrap(),
                "1.1.1.1",
                now + REFRESH_TTL_SECS + 100
            ),
            Err(RefreshError::Expired)
        );
    }

    #[test]
    fn family_and_chain_revocation() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let now = 1000;
        let l = link(&a, now, false);
        let p = a.exchange(&l, "1.1.1.1", now).unwrap();
        let other = a.exchange(&link(&a, now, false), "1.1.1.1", now).unwrap();
        let fam = a.family_of(&a.mint_link(300, now)).unwrap();
        assert_ne!(fam.len(), 0);
        let Claims::Signed { family, .. } = &l else {
            panic!()
        };
        a.revoke_family(family);
        assert_eq!(a.verify(&p.session, now), Err(AuthError::Revoked));
        assert_eq!(
            a.verify(p.refresh.as_deref().unwrap(), now),
            Err(AuthError::Revoked)
        );
        assert!(a.verify(&other.session, now).is_ok());
        // A forged token has no family.
        assert!(a.family_of("dt1.link.9.fam_a_-_r_-.1.00").is_none());
        // Revoking a session kills its chain's refresh token as well.
        let c = a.verify(&other.session, now).unwrap();
        a.revoke_session(&c);
        assert_eq!(
            a.refresh(other.refresh.as_deref().unwrap(), "1.1.1.1", now),
            Err(RefreshError::Revoked)
        );
        // Old revocation files without the new fields still load.
        std::fs::write(
            d.path().join("gateway_revoked.json"),
            r#"{"generation":0,"nonces":[]}"#,
        )
        .unwrap();
        assert!(auth(d.path()).verify(&p.session, now).is_ok());
    }

    #[test]
    fn rate_buckets_are_bounded_and_fail_closed() {
        let d = tempfile::tempdir().unwrap();
        let a = auth(d.path());
        let t = 5000;
        for _ in 0..REFRESH_RATE_LIMIT {
            assert!(a.rate_allow("1.2.3.4", t));
        }
        assert!(!a.rate_allow("1.2.3.4", t), "over the limit");
        assert!(
            a.rate_allow("1.2.3.4", t + REFRESH_RATE_WINDOW_SECS),
            "window rolled"
        );
        // Fill the map with live buckets: a new address is denied, an existing one is not evicted.
        let a = auth(d.path());
        for i in 0..MAX_RATE_BUCKETS {
            assert!(a.rate_allow(&format!("ip{i}"), t));
        }
        assert_eq!(a.rate_buckets(), MAX_RATE_BUCKETS);
        assert!(
            !a.rate_allow("newcomer", t),
            "fail closed, no eviction of live buckets"
        );
        assert!(
            a.rate_allow("ip0", t),
            "a tracked address still gets through"
        );
        // Once buckets go stale the sweep reclaims them and the newcomer is admitted.
        assert!(a.rate_allow("newcomer", t + REFRESH_RATE_WINDOW_SECS + 1));
        assert!(a.rate_buckets() <= MAX_RATE_BUCKETS);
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
