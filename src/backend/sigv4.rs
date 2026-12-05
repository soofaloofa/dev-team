//! Minimal AWS Signature Version 4 signer (header-based), hand-rolled over hmac/sha2.
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

type HmacSha256 = Hmac<Sha256>;

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// RFC 3986 percent-encoding (unreserved chars kept). `keep_slash` leaves '/' alone.
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub struct SignParams<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// Path exactly as sent on the wire (already percent-encoded once). It is encoded again for
    /// the canonical request, as required for non-S3 services.
    pub path: &'a str,
    /// Raw `k=v` query pairs (unencoded values).
    pub query: &'a [(&'a str, &'a str)],
    /// Extra headers to sign (besides host, x-amz-date, x-amz-security-token).
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
    /// `YYYYMMDDTHHMMSSZ`
    pub amz_date: &'a str,
}

/// Returns headers the caller must attach: `x-amz-date`, `authorization`, and
/// `x-amz-security-token` when a session token is present.
pub fn sign(p: &SignParams, creds: &Credentials) -> Vec<(String, String)> {
    let date = &p.amz_date[..8];
    let mut hdrs: Vec<(String, String)> = vec![
        ("host".into(), p.host.trim().into()),
        ("x-amz-date".into(), p.amz_date.into()),
    ];
    if let Some(t) = &creds.session_token {
        hdrs.push(("x-amz-security-token".into(), t.clone()));
    }
    for (k, v) in p.headers {
        hdrs.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    hdrs.sort();
    let canonical_headers: String = hdrs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = hdrs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_uri = if p.path.is_empty() {
        "/".to_string()
    } else {
        uri_encode(p.path, true)
    };
    let mut q: Vec<(String, String)> = p
        .query
        .iter()
        .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
        .collect();
    q.sort();
    let canonical_query = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        p.method,
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers,
        sha256_hex(p.body)
    );
    let scope = format!("{date}/{}/{}/aws4_request", p.region, p.service);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        p.amz_date,
        scope,
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac(
        format!("AWS4{}", creds.secret_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac(&k_date, p.region.as_bytes());
    let k_service = hmac(&k_region, p.service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex::encode(hmac(&k_signing, string_to_sign.as_bytes()));

    let mut out = vec![
        ("x-amz-date".to_string(), p.amz_date.to_string()),
        (
            "authorization".to_string(),
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
                creds.access_key
            ),
        ),
    ];
    if let Some(t) = &creds.session_token {
        out.push(("x-amz-security-token".into(), t.clone()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_get_vanilla_vector() {
        let creds = Credentials {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let out = sign(
            &SignParams {
                method: "GET",
                host: "example.amazonaws.com",
                path: "/",
                query: &[],
                headers: &[],
                body: b"",
                region: "us-east-1",
                service: "service",
                amz_date: "20150830T123600Z",
            },
            &creds,
        );
        let auth = &out.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn aws_post_vanilla_vector() {
        let creds = Credentials {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let out = sign(
            &SignParams {
                method: "POST",
                host: "example.amazonaws.com",
                path: "/",
                query: &[],
                headers: &[],
                body: b"",
                region: "us-east-1",
                service: "service",
                amz_date: "20150830T123600Z",
            },
            &creds,
        );
        let auth = &out.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert!(auth.ends_with(
            "Signature=5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
        ));
    }

    #[test]
    fn encodes_and_adds_token() {
        assert_eq!(uri_encode("a b/c:d", true), "a%20b/c%3Ad");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
        let creds = Credentials {
            access_key: "A".into(),
            secret_key: "S".into(),
            session_token: Some("T".into()),
        };
        let out = sign(
            &SignParams {
                method: "POST",
                host: "h",
                path: "/model/x%3A0/converse",
                query: &[],
                headers: &[],
                body: b"{}",
                region: "r",
                service: "bedrock",
                amz_date: "20240101T000000Z",
            },
            &creds,
        );
        assert!(out
            .iter()
            .any(|(k, v)| k == "x-amz-security-token" && v == "T"));
        let auth = &out.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert!(auth.contains("SignedHeaders=host;x-amz-date;x-amz-security-token"));
    }
}
