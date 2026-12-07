//! Auth-adjacent routes and cookie helpers: refresh rotation, `me`, mobile sign-in links and the
//! liveness / readiness probes.
use super::auth::{self, Claims, Kind, RefreshError};
use super::http::{Request, Response};
use super::{audit, now, Gateway, Via};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub(super) fn session_cookie(tok: &str, secure: bool) -> String {
    format!(
        "{}={tok}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{}",
        auth::COOKIE,
        auth::SESSION_TTL_SECS,
        if secure { "; Secure" } else { "" }
    )
}

pub(super) fn clear_cookie(secure: bool) -> String {
    format!(
        "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
        auth::COOKIE,
        if secure { "; Secure" } else { "" }
    )
}

pub(super) fn refresh_cookie(tok: &str, secure: bool, path: &str) -> String {
    format!(
        "{}={tok}; HttpOnly; SameSite=Strict; Path={}; Max-Age={}{}",
        auth::REFRESH_COOKIE,
        path,
        auth::REFRESH_TTL_SECS,
        if secure { "; Secure" } else { "" }
    )
}

pub(super) fn clear_refresh_cookie(secure: bool, path: &str) -> String {
    format!(
        "{}=; HttpOnly; SameSite=Strict; Path={}; Max-Age=0{}",
        auth::REFRESH_COOKIE,
        path,
        if secure { "; Secure" } else { "" }
    )
}

/// All `Set-Cookie` values for a freshly minted pair.
pub(super) fn pair_cookies(p: &auth::Pair, secure: bool, path: &str) -> Vec<String> {
    let mut v = vec![session_cookie(&p.session, secure)];
    match &p.refresh {
        Some(r) => v.push(refresh_cookie(r, secure, path)),
        None => v.push(clear_refresh_cookie(secure, path)),
    }
    v
}

fn with_cookies(mut r: Response, cookies: &[String]) -> Response {
    for c in cookies {
        r = r.with_header("Set-Cookie", c);
    }
    r
}

pub(super) async fn dispatch(
    gw: &Arc<Gateway>,
    req: &Request,
    m: &str,
    pattern: &str,
    claims: &Option<Claims>,
    via: Option<Via>,
) -> Option<Response> {
    Some(match (m, pattern) {
        ("GET", "/api/live") => Response::json(200, &json!({"ok": true})),
        ("GET", "/api/ready") => {
            let down = gw.shutting_down.load(Ordering::SeqCst);
            let ready = gw.ready.load(Ordering::SeqCst) && !down;
            let mut body = json!({"ready": ready});
            if down {
                body["shutting_down"] = json!(true);
            }
            Response::json(if ready { 200 } else { 503 }, &body)
        }
        ("GET", "/api/auth/me") => {
            let mut out = json!({"authenticated": false, "refreshable": false});
            match claims {
                Some(Claims::Master) => {
                    out["authenticated"] = json!(true);
                    out["kind"] = json!("master");
                }
                Some(Claims::Signed {
                    kind: Kind::Session,
                    exp,
                    ..
                }) => {
                    out["authenticated"] = json!(true);
                    out["kind"] = json!("session");
                    out["expires_at"] = json!(exp);
                }
                _ => {}
            }
            if let Some(rt) = req.cookie(auth::REFRESH_COOKIE) {
                let ip = gw.client_ip(req);
                let ok = gw.auth.refresh_usable(&rt, now())
                    && matches!(
                        gw.auth.verify(&rt, now()),
                        Ok(Claims::Signed { ref peer, .. })
                            if peer == "-" || *peer == auth::peer_tag(&ip)
                    );
                out["refreshable"] = json!(ok);
            }
            Response::json(200, &out)
        }
        ("POST", "/api/auth/refresh") => refresh(gw, req),
        ("POST", "/api/auth/mobile-link") => {
            let Some(Claims::Signed {
                kind: Kind::Session,
                nonce,
                ..
            }) = claims
            else {
                audit(gw, "auth.mobile_link", "denied", "", "session required");
                return Some(Response::error(
                    403,
                    "session_required",
                    "a signed-in dashboard session is required",
                ));
            };
            if via != Some(Via::Cookie) {
                return Some(Response::error(
                    403,
                    "session_required",
                    "the access cookie is required",
                ));
            }
            let tok = gw.auth.mint_link_opts(auth::LINK_TTL_SECS, now(), false);
            let host = req.header("host").unwrap_or("127.0.0.1");
            let scheme = if gw.is_https(req) { "https" } else { "http" };
            audit(
                gw,
                "auth.mobile_link",
                "ok",
                &format!("session:{nonce}"),
                &format!("ttl={}", auth::LINK_TTL_SECS),
            );
            Response::json(
                200,
                &json!({"url": format!("{scheme}://{host}/?token={tok}"), "token": tok, "ttl_secs": auth::LINK_TTL_SECS, "no_refresh": false}),
            )
            .with_header("Cache-Control", "no-store")
        }
        _ => return None,
    })
}

fn refresh(gw: &Arc<Gateway>, req: &Request) -> Response {
    let secure = gw.is_https(req);
    let clear = [
        clear_cookie(secure),
        clear_refresh_cookie(secure, &gw.net().refresh_path()),
    ];
    if req.header("origin").is_none() {
        audit(gw, "auth.refresh", "denied", "", "no-origin");
        return Response::error(403, "bad_origin", "Origin header required");
    }
    let ip = gw.client_ip(req);
    let t = now();
    if !gw.auth.rate_allow(&ip, t) {
        audit(gw, "auth.refresh", "denied", "", "rate-limited");
        return Response::error(429, "rate_limited", "too many refresh attempts")
            .with_header("Retry-After", &auth::REFRESH_RATE_WINDOW_SECS.to_string());
    }
    let Some(tok) = req.cookie(auth::REFRESH_COOKIE) else {
        return Response::error(401, "no_refresh_token", "no refresh cookie");
    };
    match gw.auth.refresh(&tok, &ip, t) {
        Ok(pair) => {
            audit(gw, "auth.refresh", "ok", "refresh", "rotated");
            with_cookies(
                Response::json(
                    200,
                    &json!({"ok": true, "expires_in": auth::SESSION_TTL_SECS}),
                ),
                &pair_cookies(&pair, secure, &gw.net().refresh_path()),
            )
        }
        Err(e) => {
            let outcome = if e == RefreshError::Reused {
                "reuse_detected"
            } else {
                "denied"
            };
            audit(gw, "auth.refresh", outcome, "refresh", e.code());
            let status = match e {
                RefreshError::Unavailable => 503,
                RefreshError::PeerMismatch => 403,
                _ => 401,
            };
            let terminal = e != RefreshError::Unavailable;
            let r = Response::error(status, e.code(), "refresh refused");
            if terminal {
                with_cookies(r, &clear)
            } else {
                r
            }
        }
    }
}
