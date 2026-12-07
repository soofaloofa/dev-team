//! `dev-team token` and `dev-team logout`: mint a dashboard sign-in link and revoke sessions
//! without going through the HTTP API. Both work on the shared key and revocation files under the
//! home directory; a running gateway re-reads the revocation file when it changes.
use super::auth::{self, Auth};
use crate::store::sel::{SecurityEvent, Sel};
use anyhow::{anyhow, bail, Result};
use std::path::Path;

/// File the gateway writes at start with its bound address.
pub const ADDR_FILE: &str = "gateway.addr";
const DEFAULT_ADDR: &str = "127.0.0.1:7878";

fn audit(action: &str, detail: &str) {
    let ev = SecurityEvent::new("gateway_http", action, "ok")
        .with_source("cli")
        .with_resources(detail);
    let _ = Sel::default_location().append(ev);
}

/// Listen address recorded by a running gateway (or the default).
pub fn gateway_addr(dir: &Path) -> String {
    let own = std::fs::read_to_string(dir.join(ADDR_FILE))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // The gateway's own record (`gateway.json`) is the fallback.
    let rec = || {
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("gateway.json")).ok()?).ok()?;
        v["addr"].as_str().map(String::from)
    };
    own.or_else(rec).unwrap_or_else(|| DEFAULT_ADDR.to_string())
}

/// Mint a link; returns the line(s) to print.
pub fn token_in(dir: &Path, ttl: i64, no_refresh: bool, url_only: bool) -> Result<String> {
    let a = Auth::load(dir, None)?;
    let ttl = ttl.clamp(1, auth::SESSION_TTL_SECS);
    let tok = a.mint_link_opts(ttl, chrono::Utc::now().timestamp(), no_refresh);
    let url = format!("http://{}/?token={tok}", gateway_addr(dir));
    audit(
        "auth.token_mint",
        &format!("ttl={ttl} no_refresh={no_refresh}"),
    );
    if url_only {
        return Ok(url);
    }
    let mut s = format!("{url}\n");
    s += &format!(
        "Valid for {ttl}s to sign in; the session lasts {}h{}.",
        auth::SESSION_TTL_SECS / 3600,
        if no_refresh {
            " and will not renew"
        } else {
            " and renews while the browser stays active"
        }
    );
    Ok(s)
}

/// Pull the token out of a sign-in URL (or accept a bare token).
pub fn token_from_link(link: &str) -> Option<String> {
    let link = link.trim();
    if let Some((_, q)) = link.split_once('?') {
        return super::http::parse_query(q.split('#').next().unwrap_or(q))
            .get("token")
            .cloned();
    }
    link.starts_with("dt1.").then(|| link.to_string())
}

/// Revoke every session (`link = None`) or one credential family.
pub fn logout_in(dir: &Path, link: Option<&str>) -> Result<String> {
    let a = Auth::load(dir, None)?;
    match link {
        None => {
            a.revoke_all();
            audit("auth.logout_all", "cli");
            Ok("Ended every dashboard link, session and refresh chain.".into())
        }
        Some(l) => {
            let tok = token_from_link(l).ok_or_else(|| anyhow!("no token found in the link"))?;
            let Some(fam) = a.family_of(&tok) else {
                bail!("that link was not issued by this gateway (signature does not verify)");
            };
            a.revoke_family(&fam);
            audit("auth.logout_family", "cli");
            Ok("Ended that link and every session and refresh chain minted from it.".into())
        }
    }
}

pub fn token_cmd(ttl: i64, no_refresh: bool, url_only: bool) -> Result<String> {
    token_in(&crate::paths::home(), ttl, no_refresh, url_only)
}

pub fn logout_cmd(link: Option<&str>) -> Result<String> {
    logout_in(&crate::paths::home(), link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpgw::auth::{AuthError, Claims, Kind};

    #[test]
    fn token_uses_gateway_addr_and_flags() {
        let d = tempfile::tempdir().unwrap();
        let out = token_in(d.path(), 60, false, true).unwrap();
        assert!(
            out.starts_with("http://127.0.0.1:7878/?token=dt1.link."),
            "{out}"
        );
        std::fs::write(d.path().join(ADDR_FILE), "127.0.0.1:9999\n").unwrap();
        let out = token_in(d.path(), 60, true, true).unwrap();
        assert!(out.starts_with("http://127.0.0.1:9999/?token="));
        let tok = token_from_link(&out).unwrap();
        let a = Auth::load(d.path(), None).unwrap();
        let Ok(Claims::Signed {
            kind: Kind::Link,
            no_refresh,
            ..
        }) = a.verify(&tok, chrono::Utc::now().timestamp())
        else {
            panic!()
        };
        assert!(no_refresh);
        assert!(token_in(d.path(), 60, false, false)
            .unwrap()
            .contains("renews"));
    }

    #[test]
    fn logout_all_and_family_hit_a_running_auth() {
        let d = tempfile::tempdir().unwrap();
        // A "running gateway" holds its own Auth over the same files.
        let gw = Auth::load(d.path(), None).unwrap();
        let now = chrono::Utc::now().timestamp();
        let link = gw.mint_link(300, now);
        let lc = gw.verify(&link, now).unwrap();
        let pair = gw.exchange(&lc, "10.0.0.1", now).unwrap();
        assert!(gw.verify(&pair.session, now).is_ok());
        let other = gw.mint_link(300, now);
        let oc = gw.verify(&other, now).unwrap();
        let pair2 = gw.exchange(&oc, "10.0.0.1", now).unwrap();
        // Revoke one family through the CLI path.
        let url = format!("http://x/?token={link}");
        logout_in(d.path(), Some(&url)).unwrap();
        assert_eq!(gw.verify(&pair.session, now), Err(AuthError::Revoked));
        assert_eq!(gw.verify(&link, now), Err(AuthError::Revoked));
        assert!(
            gw.verify(&pair2.session, now).is_ok(),
            "other family survives"
        );
        assert!(logout_in(d.path(), Some("http://x/?token=dt1.junk")).is_err());
        // Everything.
        logout_in(d.path(), None).unwrap();
        assert_eq!(gw.verify(&pair2.session, now), Err(AuthError::Revoked));
        assert_eq!(
            gw.refresh(pair2.refresh.as_deref().unwrap(), "10.0.0.1", now),
            Err(auth::RefreshError::Revoked)
        );
    }
}
