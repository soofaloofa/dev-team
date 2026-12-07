//! Pluggable embedding providers: a deterministic local feature-hashing fallback and a Bedrock
//! Titan / Cohere provider (SigV4 or bearer, endpoint-overridable for tests).
use crate::backend::bedrock::creds::{self, Auth};
use crate::backend::bedrock::sigv4;
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[async_trait]
pub trait Embedder: Send + Sync {
    /// Identifies the vector space; vectors with a different signature are never compared.
    fn sig(&self) -> String;
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}

pub fn normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in v.iter_mut() {
            *x /= n;
        }
    }
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut d, mut na, mut nb) = (0f32, 0f32, 0f32);
    for (x, y) in a.iter().zip(b) {
        d += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        d / (na.sqrt() * nb.sqrt())
    }
}

pub fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}
pub fn from_blob(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// Deterministic local embedder: signed feature hashing of unigrams and bigrams.
pub struct HashEmbedder {
    pub dim: usize,
}

impl Default for HashEmbedder {
    fn default() -> Self {
        Self { dim: 256 }
    }
}

impl HashEmbedder {
    pub fn embed_one(&self, text: &str) -> Vec<f32> {
        let toks = crate::store::tokens(text);
        let mut v = vec![0f32; self.dim];
        let mut add = |feat: &str, w: f32| {
            let h = Sha256::digest(feat.as_bytes());
            let idx = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize % self.dim;
            let sign = if h[4] & 1 == 0 { 1.0 } else { -1.0 };
            v[idx] += sign * w;
        };
        for t in &toks {
            add(t, 1.0);
        }
        for w in toks.windows(2) {
            add(&format!("{} {}", w[0], w[1]), 0.5);
        }
        normalize(&mut v);
        v
    }
}

#[async_trait]
impl Embedder for HashEmbedder {
    fn sig(&self) -> String {
        format!("local-hash-v1:{}", self.dim)
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }
}

/// Stands in for a configured embedder that could not be built (e.g. an unsupported model id):
/// every call reports why, so misconfiguration is visible instead of silently downgraded.
pub struct BrokenEmbedder {
    model: String,
    reason: String,
}

impl BrokenEmbedder {
    pub fn new(model: &str, reason: String) -> Self {
        Self {
            model: model.to_string(),
            reason,
        }
    }
}

#[async_trait]
impl Embedder for BrokenEmbedder {
    fn sig(&self) -> String {
        format!("unavailable:{}", self.model)
    }
    async fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>> {
        bail!("{}", self.reason)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Titan,
    Cohere,
}

pub fn family_of(model: &str) -> Result<Family> {
    let m = model.to_ascii_lowercase();
    if m.contains("titan-embed") {
        Ok(Family::Titan)
    } else if m.contains("cohere.embed") {
        Ok(Family::Cohere)
    } else {
        bail!("unsupported embedding model `{model}` (expected amazon.titan-embed-* or cohere.embed-*)")
    }
}

/// Bedrock `InvokeModel` embedding provider.
pub struct BedrockEmbedder {
    model: String,
    family: Family,
    region: String,
    profile: Option<String>,
    endpoint: Option<String>,
    auth: Option<Auth>,
    dimensions: Option<u32>,
    retries: u32,
    backoff: Duration,
    client: reqwest::Client,
}

impl BedrockEmbedder {
    pub fn new(model: &str, region: &str) -> Result<Self> {
        Ok(Self {
            family: family_of(model)?,
            model: model.into(),
            region: region.into(),
            profile: None,
            endpoint: None,
            auth: None,
            dimensions: None,
            retries: 3,
            backoff: Duration::from_millis(400),
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
        })
    }
    pub fn with_endpoint(mut self, e: &str) -> Self {
        self.endpoint = Some(e.trim_end_matches('/').into());
        self
    }
    pub fn with_auth(mut self, a: Auth) -> Self {
        self.auth = Some(a);
        self
    }
    pub fn with_profile(mut self, p: Option<String>) -> Self {
        self.profile = p;
        self
    }
    pub fn with_dimensions(mut self, d: Option<u32>) -> Self {
        self.dimensions = d;
        self
    }
    pub fn with_backoff(mut self, retries: u32, base: Duration) -> Self {
        self.retries = retries;
        self.backoff = base;
        self
    }

    fn base(&self) -> String {
        self.endpoint
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-runtime.{}.amazonaws.com", self.region))
    }

    async fn invoke(&self, body: &Value) -> Result<Value> {
        let payload = serde_json::to_vec(body)?;
        let path = format!("/model/{}/invoke", sigv4::uri_encode(&self.model, false));
        let base = self.base();
        let host = base
            .split_once("://")
            .map(|x| x.1)
            .unwrap_or(&base)
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        let mut attempt = 0u32;
        loop {
            let auth = match &self.auth {
                Some(a) => a.clone(),
                None => creds::resolve(self.profile.as_deref()).await?.auth,
            };
            let mut rb = self
                .client
                .post(format!("{base}{path}"))
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(payload.clone());
            match &auth {
                Auth::Bearer(t) => rb = rb.bearer_auth(t),
                Auth::Sigv4(c) => {
                    let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                    let hs = sigv4::sign(
                        &sigv4::SignParams {
                            method: "POST",
                            host: &host,
                            path: &path,
                            query: &[],
                            headers: &[],
                            body: &payload,
                            region: &self.region,
                            service: "bedrock",
                            amz_date: &amz_date,
                        },
                        c,
                    );
                    for (k, v) in hs {
                        rb = rb.header(k, v);
                    }
                }
            }
            let res = rb.send().await;
            let (status, text) = match res {
                Ok(r) => {
                    let s = r.status().as_u16();
                    (s, r.text().await.unwrap_or_default())
                }
                Err(e) => (0, e.to_string()),
            };
            if (200..300).contains(&status) {
                return serde_json::from_str(&text)
                    .map_err(|e| anyhow!("bad embedding reply: {e}"));
            }
            let transient = status == 0 || status == 429 || status >= 500;
            if transient && attempt < self.retries {
                attempt += 1;
                tokio::time::sleep(self.backoff * attempt).await;
                continue;
            }
            bail!(
                "bedrock embeddings failed ({status}): {}",
                crate::redact::redact(&text.chars().take(300).collect::<String>())
            );
        }
    }
}

fn floats(v: &Value) -> Option<Vec<f32>> {
    v.as_array()?
        .iter()
        .map(|x| x.as_f64().map(|f| f as f32))
        .collect()
}

#[async_trait]
impl Embedder for BedrockEmbedder {
    fn sig(&self) -> String {
        format!("bedrock:{}:{}", self.model, self.dimensions.unwrap_or(0))
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        match self.family {
            Family::Titan => {
                for t in texts {
                    let mut body = json!({"inputText": t, "normalize": true});
                    if let Some(d) = self.dimensions {
                        body["dimensions"] = json!(d);
                    }
                    let r = self.invoke(&body).await?;
                    let mut v = floats(&r["embedding"])
                        .ok_or_else(|| anyhow!("no `embedding` in reply"))?;
                    normalize(&mut v);
                    out.push(v);
                }
            }
            Family::Cohere => {
                for batch in texts.chunks(96) {
                    let body =
                        json!({"texts": batch, "input_type": "search_document", "truncate": "END"});
                    let r = self.invoke(&body).await?;
                    let arr = r["embeddings"]
                        .as_array()
                        .or_else(|| r["embeddings"]["float"].as_array())
                        .ok_or_else(|| anyhow!("no `embeddings` in reply"))?;
                    if arr.len() != batch.len() {
                        bail!(
                            "embedding count mismatch ({} for {})",
                            arr.len(),
                            batch.len()
                        );
                    }
                    for e in arr {
                        let mut v = floats(e).ok_or_else(|| anyhow!("bad embedding vector"))?;
                        normalize(&mut v);
                        out.push(v);
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Query-side variant: Cohere distinguishes query vs document input types.
pub async fn embed_query(e: &dyn Embedder, text: &str) -> Result<Vec<f32>> {
    let mut v = e.embed(&[text.to_string()]).await?;
    v.pop().ok_or_else(|| anyhow!("empty embedding reply"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backend::bedrock::sigv4::Credentials;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn hash_embedder_is_deterministic_and_semantic_ish() {
        let e = HashEmbedder::default();
        let v = e
            .embed(&[
                "alpha beta gamma".into(),
                "alpha beta gamma".into(),
                "zzz qqq".into(),
            ])
            .await
            .unwrap();
        assert_eq!(v[0], v[1]);
        assert!(cosine(&v[0], &v[1]) > 0.999);
        let q = e.embed_one("alpha beta");
        assert!(cosine(&q, &v[0]) > cosine(&q, &v[2]));
        assert_eq!(from_blob(&to_blob(&v[0])), v[0]);
    }

    #[test]
    fn family_detection() {
        assert_eq!(
            family_of("amazon.titan-embed-text-v2:0").unwrap(),
            Family::Titan
        );
        assert_eq!(
            family_of("cohere.embed-english-v3").unwrap(),
            Family::Cohere
        );
        assert!(family_of("anthropic.claude").is_err());
    }

    /// Tiny one-connection-at-a-time HTTP mock; `handler(path, headers+body) -> (status, body)`.
    pub(crate) async fn mock_server(
        handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let h = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else {
                    break;
                };
                let h = h.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = s.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        let txt = String::from_utf8_lossy(&buf).to_string();
                        if let Some(p) = txt.find("\r\n\r\n") {
                            let cl = txt[..p]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= p + 4 + cl {
                                break;
                            }
                        }
                    }
                    let txt = String::from_utf8_lossy(&buf).to_string();
                    let path = txt.split_whitespace().nth(1).unwrap_or("").to_string();
                    let (st, body) = h(&path, &txt);
                    let resp = format!(
                        "HTTP/1.1 {st} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn titan_via_mock_server_with_sigv4_and_retry() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls = Arc::new(Mutex::new(0u32));
        let (s2, c2) = (seen.clone(), calls.clone());
        let url = mock_server(move |path, req| {
            s2.lock().unwrap().push(format!("{path}\n{req}"));
            let mut c = c2.lock().unwrap();
            *c += 1;
            if *c == 1 {
                (429, "{\"message\":\"slow down\"}".into())
            } else {
                (
                    200,
                    "{\"embedding\":[3.0,4.0],\"inputTextTokenCount\":3}".into(),
                )
            }
        })
        .await;
        let e = BedrockEmbedder::new("amazon.titan-embed-text-v2:0", "us-east-1")
            .unwrap()
            .with_endpoint(&url)
            .with_dimensions(Some(2))
            .with_backoff(2, Duration::from_millis(5))
            .with_auth(Auth::Sigv4(Credentials {
                access_key: "AKID".into(),
                secret_key: "SECRET".into(),
                session_token: None,
            }));
        let v = e.embed(&["hello".into()]).await.unwrap();
        assert_eq!(v.len(), 1);
        assert!((v[0][0] - 0.6).abs() < 1e-5 && (v[0][1] - 0.8).abs() < 1e-5);
        assert_eq!(*calls.lock().unwrap(), 2);
        let s = seen.lock().unwrap();
        assert!(
            s[1].starts_with("/model/amazon.titan-embed-text-v2%3A0/invoke"),
            "{}",
            s[1]
        );
        assert!(s[1]
            .to_lowercase()
            .contains("authorization: aws4-hmac-sha256"));
        assert!(s[1].contains("\"inputText\":\"hello\"") && s[1].contains("\"dimensions\":2"));
        assert!(e.sig().contains("titan"));
    }

    #[tokio::test]
    async fn cohere_batch_and_errors() {
        let url = mock_server(|_, req| {
            if req.contains("\"texts\"") && req.contains("search_document") {
                (200, "{\"embeddings\":[[1,0],[0,2]]}".into())
            } else {
                (400, "{}".into())
            }
        })
        .await;
        let e = BedrockEmbedder::new("cohere.embed-english-v3", "us-east-1")
            .unwrap()
            .with_endpoint(&url)
            .with_auth(Auth::Bearer("tok".into()));
        let v = e.embed(&["a".into(), "b".into()]).await.unwrap();
        assert_eq!(v, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);

        let bad = mock_server(|_, _| (403, "{\"message\":\"nope\"}".into())).await;
        let e = BedrockEmbedder::new("amazon.titan-embed-text-v1", "us-east-1")
            .unwrap()
            .with_endpoint(&bad)
            .with_auth(Auth::Bearer("tok".into()));
        let err = e.embed(&["x".into()]).await.unwrap_err().to_string();
        assert!(err.contains("403"), "{err}");
    }
}
