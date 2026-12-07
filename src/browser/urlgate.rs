//! The browser URL gate: public http(s) pages, or a loopback origin the operator listed.
//! Ported from the Python `url_gate`. The gate judges a URL by how its host is written (any IPv4
//! encoding the browser would normalise is resolved first); `vet_name` additionally resolves a
//! public DNS name before the browser opens it. The same predicate runs on the URL an op asks to
//! open and on the URL a navigation actually landed on, so a redirect cannot reach further than
//! the request could.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::{Host, Url};

/// `host:port` entries (`localhost:5173`, `127.0.0.1:3000`, `[::1]:8080`) that may be browsed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LocalOrigins {
    entries: Vec<String>,
    /// Ports that are always refused even when listed (the dev-team gateway itself).
    pub refuse_ports: Vec<u16>,
}

impl LocalOrigins {
    pub fn new(entries: impl IntoIterator<Item = String>, refuse_ports: Vec<u16>) -> Self {
        Self {
            entries: entries
                .into_iter()
                .map(|e| e.trim().to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect(),
            refuse_ports,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn entries_len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Allowed; the DNS name (if any) still has to be vetted by `vet_name`.
    Allow {
        dns_name: Option<String>,
    },
    Deny(String),
}

fn deny(why: &str) -> Verdict {
    Verdict::Deny(why.to_string())
}

fn has_forbidden(raw: &str) -> bool {
    raw.contains('\\')
        || raw
            .chars()
            .any(|c| c == ' ' || (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// `about:blank` is the empty page; nothing to gate.
pub fn is_blank(url: &str) -> bool {
    url.trim().eq_ignore_ascii_case("about:blank")
}

pub fn judge(url: &str, local: &LocalOrigins) -> Verdict {
    let raw = url.trim();
    if raw.is_empty() {
        return deny("empty URL");
    }
    if has_forbidden(raw) {
        return deny("URL contains whitespace, control characters or a backslash");
    }
    let parsed = match Url::parse(raw) {
        Ok(u) => u,
        Err(_) => return deny("not a valid absolute URL"),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return deny("only http and https pages can be browsed");
    }
    let Some(host) = parsed.host() else {
        return deny("URL has no host");
    };
    if let Err(e) = crate::governance::effective().check_url(raw) {
        return Verdict::Deny(format!("egress policy: {e}"));
    }
    // An operator-listed loopback origin, exactly.
    if let Some(v) = judge_local(&parsed, &host, local) {
        return v;
    }
    match host {
        Host::Ipv4(a) => {
            if v4_is_global(a) {
                Verdict::Allow { dns_name: None }
            } else {
                deny("private, loopback or link-local address")
            }
        }
        Host::Ipv6(a) => {
            if v6_is_global(a) {
                Verdict::Allow { dns_name: None }
            } else {
                deny("private, loopback or link-local address")
            }
        }
        Host::Domain(d) => {
            let d = d.to_ascii_lowercase();
            let d = d.trim_end_matches('.');
            if d.is_empty()
                || d == "localhost"
                || d.ends_with(".localhost")
                || d == "ip6-localhost"
                || d == "ip6-loopback"
            {
                return deny("loopback host names are not browsable unless listed");
            }
            if !d.is_ascii() {
                return deny("non-ASCII host (use the punycode form)");
            }
            Verdict::Allow {
                dns_name: Some(d.to_string()),
            }
        }
    }
}

/// `Some(verdict)` when `url` names a loopback origin: allowed only if it is listed exactly.
fn judge_local(parsed: &Url, host: &Host<&str>, local: &LocalOrigins) -> Option<Verdict> {
    let is_loop = match host {
        Host::Ipv4(a) => a.is_loopback(),
        Host::Ipv6(a) => a.is_loopback(),
        Host::Domain(d) => {
            let d = d.to_ascii_lowercase();
            d == "localhost"
        }
    };
    if !is_loop {
        return None;
    }
    if local.is_empty() || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let h = match host {
        Host::Ipv6(a) => format!("[{a}]"),
        Host::Ipv4(a) => a.to_string(),
        Host::Domain(d) => d.to_ascii_lowercase(),
    };
    let key = format!("{h}:{port}");
    // The listed spelling must match what the operator typed (alt encodings parse to dotted
    // quad above, so `0x7f000001:80` only passes when `127.0.0.1:80` is listed).
    let spelled = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let raw_matches = !matches!(host, Host::Ipv4(_))
        || spelled == h
        || raw_host_is_dotted_quad(parsed.as_str(), &h);
    if local.entries.contains(&key) && raw_matches {
        if local.refuse_ports.contains(&port) {
            return Some(deny("that port is the dev-team gateway itself"));
        }
        return Some(Verdict::Allow { dns_name: None });
    }
    None
}

fn raw_host_is_dotted_quad(url: &str, quad: &str) -> bool {
    url.split_once("://")
        .map(|x| x.1)
        .and_then(|r| r.split(['/', '?', '#']).next())
        .map(|a| a.rsplit('@').next().unwrap_or(a))
        .map(|a| a.split(':').next().unwrap_or(a).eq_ignore_ascii_case(quad))
        .unwrap_or(false)
}

pub fn allowed(url: &str, local: &LocalOrigins) -> bool {
    matches!(judge(url, local), Verdict::Allow { .. })
}

/// The reason a URL is refused, or `None` when it may be browsed (blank page included).
pub fn refusal(url: &str, local: &LocalOrigins) -> Option<String> {
    if is_blank(url) {
        return None;
    }
    match judge(url, local) {
        Verdict::Allow { .. } => None,
        Verdict::Deny(w) => Some(w),
    }
}

/// Resolve a public DNS name the gate admitted and refuse it if any address is not global.
pub async fn vet_name(name: &str) -> Result<(), String> {
    let addrs = match tokio::net::lookup_host((name, 443)).await {
        Ok(a) => a.collect::<Vec<_>>(),
        // An unresolvable name cannot reach anything; the browser reports its own error.
        Err(_) => return Ok(()),
    };
    for a in addrs {
        let ok = match a.ip() {
            IpAddr::V4(v) => v4_is_global(v),
            IpAddr::V6(v) => v6_is_global(v),
        };
        if !ok {
            return Err(format!(
                "{name} resolves to a non-public address ({})",
                a.ip()
            ));
        }
    }
    Ok(())
}

pub fn v4_is_global(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_unspecified()
        || a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_broadcast()
        || a.is_documentation()
        || a.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18/15
        || o[0] >= 240) // reserved
}

pub fn v6_is_global(a: Ipv6Addr) -> bool {
    if a.is_unspecified() || a.is_loopback() || a.is_multicast() {
        return false;
    }
    let s = a.segments();
    if (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 {
        return false; // unique local, link local
    }
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return false; // documentation
    }
    if let Some(v4) = a.to_ipv4_mapped() {
        return v4_is_global(v4);
    }
    // 6to4 embeds an IPv4 in segments 1-2; NAT64 well-known prefix in the last 32 bits.
    if s[0] == 0x2002 {
        let v4 = Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        return v4_is_global(v4);
    }
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return v4_is_global(v4);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> LocalOrigins {
        LocalOrigins::default()
    }
    fn local(e: &[&str], refuse: &[u16]) -> LocalOrigins {
        LocalOrigins::new(e.iter().map(|s| s.to_string()), refuse.to_vec())
    }

    #[test]
    fn public_pages_pass() {
        assert!(allowed("https://example.com/a?b=1", &none()));
        assert!(allowed("http://8.8.8.8/", &none()));
        assert!(allowed("https://[2606:4700::1111]/", &none()));
        assert_eq!(
            judge("https://Example.COM./x", &none()),
            Verdict::Allow {
                dns_name: Some("example.com".into())
            }
        );
    }

    #[test]
    fn private_and_special_addresses_refused() {
        for u in [
            "http://127.0.0.1/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[2002:7f00:1::]/",
            "http://localhost/",
            "http://app.localhost/",
        ] {
            assert!(!allowed(u, &none()), "{u}");
        }
    }

    #[test]
    fn alternate_ipv4_encodings_refused() {
        for u in [
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "http://2852039166/",
            "http://%31%32%37.0.0.1/",
            "http://loc%61lhost/",
        ] {
            assert!(!allowed(u, &none()), "{u}");
        }
    }

    #[test]
    fn parser_differentials_and_schemes_refused() {
        for u in [
            "http://169.254.169.254\\@example.com/",
            "http://exa mple.com/",
            "http://exam\nple.com/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "ftp://example.com/",
            "chrome://settings",
            "example.com",
            "",
        ] {
            assert!(!allowed(u, &none()), "{u:?}");
        }
    }

    #[test]
    fn listed_loopback_origins_exact_match_only() {
        let l = local(&["localhost:5173", "127.0.0.1:3000", "[::1]:8080"], &[3000]);
        assert!(allowed("http://localhost:5173/app", &l));
        assert!(allowed("http://[::1]:8080/", &l));
        // Not listed: other port, other scheme default port, other spelling.
        assert!(!allowed("http://localhost:5174/", &l));
        // The origin is host:port, as in the Python gate; the scheme does not change it.
        assert!(allowed("https://localhost:5173/", &l));
        assert!(!allowed("http://127.0.0.1:5173/", &l));
        assert!(!allowed("http://2130706433:3000/", &l));
        assert!(!allowed("http://0x7f000001:3000/", &l));
        // Gateway port refused even though listed.
        assert!(!allowed("http://127.0.0.1:3000/", &l));
        // Userinfo refused.
        assert!(!allowed("http://user@localhost:5173/", &l));
        // Subdomain of localhost is never allowed by a localhost entry.
        assert!(!allowed("http://a.localhost:5173/", &l));
        // Listing nothing refuses all loopback.
        assert!(!allowed("http://localhost:5173/", &none()));
    }

    #[test]
    fn blank_page_is_not_gated() {
        assert_eq!(refusal("about:blank", &none()), None);
        assert!(refusal("http://127.0.0.1/", &none()).is_some());
    }

    #[tokio::test]
    async fn vet_name_refuses_names_resolving_inward() {
        // `localhost` resolves to loopback everywhere; vet_name is the second pass for names.
        assert!(vet_name("localhost").await.is_err());
        // Unresolvable names pass (the browser reports its own error).
        assert!(vet_name("no-such-host.invalid").await.is_ok());
    }
}
