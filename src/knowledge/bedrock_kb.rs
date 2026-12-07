//! Amazon Bedrock Knowledge Base sources. A `bedrock_kb` source holds no local items: its
//! properties name one or more knowledge bases (`kb_ids`, `region`, optional `profile`) and every
//! search queries them live through the bedrock-agent-runtime `Retrieve` API, SigV4-signed (or
//! bearer) like the embedding provider. An unreachable knowledge base is dropped with a note.
use crate::backend::bedrock::creds::{self, Auth};
use crate::backend::bedrock::sigv4;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::time::Duration;

pub const KIND: &str = "bedrock_kb";
/// Most knowledge bases one source may name.
pub const MAX_KBS: usize = 5;

/// Normalize a comma-separated list of ids or ARNs to distinct, sorted 10-character ids.
pub fn normalize_ids(spec: &str) -> Result<Vec<String>> {
    let mut ids: Vec<String> = vec![];
    for raw in spec.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let id = if raw.starts_with("arn:") {
            raw.rsplit('/').next().unwrap_or("")
        } else {
            raw
        };
        if id.len() != 10 || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("`{raw}` is not a knowledge base id (10 letters or digits) or ARN");
        }
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        bail!("give at least one knowledge base id");
    }
    if ids.len() > MAX_KBS {
        bail!("at most {MAX_KBS} knowledge bases per source");
    }
    ids.sort();
    Ok(ids)
}

pub fn canonical_uri(region: &str, ids: &[String]) -> String {
    format!("bedrock-kb://{region}/{}", ids.join(","))
}

/// `(region, ids)` from a canonical uri.
pub fn parse_uri(uri: &str) -> Option<(String, Vec<String>)> {
    let rest = uri.strip_prefix("bedrock-kb://")?;
    let (region, ids) = rest.split_once('/')?;
    Some((
        region.to_string(),
        ids.split(',').map(String::from).collect(),
    ))
}

/// One retrieved passage.
#[derive(Debug, Clone, PartialEq)]
pub struct Passage {
    pub kb_id: String,
    pub text: String,
    /// S3 URI or web URL of the source document, when the service names one.
    pub location: Option<String>,
    pub score: f64,
}

#[derive(Clone, Default)]
pub struct Remote {
    /// Base URL override (tests, VPC endpoints).
    pub endpoint: Option<String>,
    /// Fixed credentials (tests); otherwise resolved from env / profile.
    pub auth: Option<Auth>,
}

impl Remote {
    fn base(&self, region: &str) -> String {
        self.endpoint
            .clone()
            .map(|e| e.trim_end_matches('/').to_string())
            .unwrap_or_else(|| format!("https://bedrock-agent-runtime.{region}.amazonaws.com"))
    }

    /// Query one knowledge base.
    pub async fn retrieve(
        &self,
        region: &str,
        profile: Option<&str>,
        kb_id: &str,
        query: &str,
        n: usize,
    ) -> Result<Vec<Passage>> {
        let body = serde_json::to_vec(&json!({
            "retrievalQuery": {"text": query},
            "retrievalConfiguration": {"vectorSearchConfiguration": {"numberOfResults": n}},
        }))?;
        let path = format!(
            "/knowledgebases/{}/retrieve",
            sigv4::uri_encode(kb_id, false)
        );
        let base = self.base(region);
        let host = base
            .split_once("://")
            .map(|x| x.1)
            .unwrap_or(&base)
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        let auth = match &self.auth {
            Some(a) => a.clone(),
            None => creds::resolve(profile).await?.auth,
        };
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        let mut rb = client
            .post(format!("{base}{path}"))
            .header("content-type", "application/json")
            .body(body.clone());
        match &auth {
            Auth::Bearer(t) => rb = rb.bearer_auth(t),
            Auth::Sigv4(c) => {
                let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                for (k, v) in sigv4::sign(
                    &sigv4::SignParams {
                        method: "POST",
                        host: &host,
                        path: &path,
                        query: &[],
                        headers: &[],
                        body: &body,
                        region,
                        service: "bedrock",
                        amz_date: &amz_date,
                    },
                    c,
                ) {
                    rb = rb.header(k, v);
                }
            }
        }
        let r = rb.send().await.map_err(|e| anyhow!("{e}"))?;
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            bail!(
                "knowledge base {kb_id} answered {status}: {}",
                crate::redact::redact(&text.chars().take(200).collect::<String>())
            );
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| anyhow!("bad reply: {e}"))?;
        Ok(parse_results(kb_id, &v))
    }
}

pub fn parse_results(kb_id: &str, v: &Value) -> Vec<Passage> {
    v.get("retrievalResults")
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    let text = r.pointer("/content/text")?.as_str()?.trim().to_string();
                    if text.is_empty() {
                        return None;
                    }
                    let location = r
                        .pointer("/location/s3Location/uri")
                        .or_else(|| r.pointer("/location/webLocation/url"))
                        .or_else(|| r.pointer("/location/confluenceLocation/url"))
                        .or_else(|| r.pointer("/location/sharePointLocation/url"))
                        .and_then(|x| x.as_str())
                        .map(String::from);
                    Some(Passage {
                        kb_id: kb_id.to_string(),
                        text,
                        location,
                        score: r.get("score").and_then(|s| s.as_f64()).unwrap_or(0.0),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn ids_are_validated_and_canonical() {
        let ids = normalize_ids("ABCDEFGHIJ, arn:aws:bedrock:us-east-1:123456789012:knowledge-base/0123456789,ABCDEFGHIJ").unwrap();
        assert_eq!(ids, vec!["0123456789", "ABCDEFGHIJ"]);
        assert_eq!(
            canonical_uri("us-east-1", &ids),
            "bedrock-kb://us-east-1/0123456789,ABCDEFGHIJ"
        );
        assert_eq!(
            parse_uri("bedrock-kb://eu-west-1/AAAAAAAAAA"),
            Some(("eu-west-1".into(), vec!["AAAAAAAAAA".into()]))
        );
        assert!(normalize_ids("short").is_err());
        assert!(normalize_ids("bad id here").is_err());
        assert!(normalize_ids(" , ").is_err());
        assert!(
            normalize_ids("AAAAAAAAA1,AAAAAAAAA2,AAAAAAAAA3,AAAAAAAAA4,AAAAAAAAA5,AAAAAAAAA6")
                .is_err()
        );
    }

    #[test]
    fn parses_results() {
        let v = json!({"retrievalResults":[
            {"content":{"text":"alpha"},"location":{"type":"S3","s3Location":{"uri":"s3://b/k.md"}},"score":0.9},
            {"content":{"text":" "},"score":0.1},
            {"content":{"text":"beta"},"location":{"webLocation":{"url":"https://x"}}}]});
        let p = parse_results("K", &v);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].location.as_deref(), Some("s3://b/k.md"));
        assert_eq!(p[1].location.as_deref(), Some("https://x"));
    }

    #[tokio::test]
    async fn retrieve_against_mock_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"retrievalResults":[{"content":{"text":"kb says hi"},"score":0.7}]}"#;
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            req
        });
        let r = Remote {
            endpoint: Some(format!("http://127.0.0.1:{port}")),
            auth: Some(Auth::Bearer("tok".into())),
        };
        let p = r
            .retrieve("us-east-1", None, "ABCDEFGHIJ", "hello", 3)
            .await
            .unwrap();
        assert_eq!(p[0].text, "kb says hi");
        let req = h.join().unwrap();
        assert!(
            req.starts_with("POST /knowledgebases/ABCDEFGHIJ/retrieve"),
            "{req}"
        );
        assert!(req.to_lowercase().contains("authorization: bearer tok"));
        assert!(req.contains("\"numberOfResults\":3"));
    }

    #[tokio::test]
    async fn unreachable_endpoint_is_an_error() {
        let r = Remote {
            endpoint: Some("http://127.0.0.1:1".into()),
            auth: Some(Auth::Bearer("t".into())),
        };
        assert!(r
            .retrieve("us-east-1", None, "ABCDEFGHIJ", "q", 3)
            .await
            .is_err());
    }
}
