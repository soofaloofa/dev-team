//! Pluggable text embeddings for semantic memory search.
//!
//! * [`HashEmbedder`]: deterministic, offline feature hashing of word and character-trigram
//!   features (the always-available fallback; also what tests use).
//! * [`BedrockEmbedder`]: Amazon Titan Text Embeddings or Cohere Embed through Bedrock
//!   `InvokeModel` (SigV4 or bearer auth, endpoint overridable for tests).
//!
//! The trait is synchronous because prompt assembly is; the Bedrock provider runs its request on
//! a short-lived thread with its own runtime, so it is safe to call from inside or outside tokio.
use crate::backend::bedrock::creds::{self, Auth};
use crate::backend::bedrock::sigv4;
use crate::memcfg::MemorySettings;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;

pub trait Embedder: Send + Sync {
    /// Stable identity of provider + model + dimension; stored vectors from a different id are
    /// re-embedded.
    fn id(&self) -> String;
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    /// Queries may use a different input type than documents (Cohere does).
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        self.embed_documents(&[text.to_string()])?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("embedder returned no vector"))
    }
}

pub fn normalize(v: &mut [f32]) {
    let n: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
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
    let (mut dot, mut na, mut nb) = (0f32, 0f32, 0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Little-endian f32 bytes as base64 (the sidecar index encoding).
pub fn encode_vec(v: &[f32]) -> String {
    use base64::Engine as _;
    let mut b = Vec::with_capacity(v.len() * 4);
    for x in v {
        b.extend_from_slice(&x.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(b)
}

pub fn decode_vec(s: &str) -> Option<Vec<f32>> {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
    if b.len() % 4 != 0 {
        return None;
    }
    Some(
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect(),
    )
}

// ---------------------------------------------------------------------------------------------
// Local deterministic fallback

#[derive(Debug, Clone)]
pub struct HashEmbedder {
    pub dim: usize,
}

impl HashEmbedder {
    pub fn new(dim: usize) -> Self {
        Self {
            dim: dim.clamp(16, 4096),
        }
    }

    fn bucket(&self, feature: &str) -> (usize, f32) {
        // FNV-1a: stable across platforms and releases (unlike DefaultHasher).
        let mut h: u64 = 0xcbf29ce484222325;
        for b in feature.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let sign = if (h >> 63) & 1 == 1 { -1.0 } else { 1.0 };
        ((h % self.dim as u64) as usize, sign)
    }

    pub fn embed_one(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0f32; self.dim];
        let lower = text.to_lowercase();
        for w in lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 2)
        {
            let (i, s) = self.bucket(&format!("w:{w}"));
            v[i] += 2.0 * s;
            let padded: Vec<char> = format!(" {w} ").chars().collect();
            for t in padded.windows(3) {
                let tri: String = t.iter().collect();
                let (i, s) = self.bucket(&format!("t:{tri}"));
                v[i] += s;
            }
        }
        normalize(&mut v);
        v
    }
}

impl Embedder for HashEmbedder {
    fn id(&self) -> String {
        format!("local-hash-{}", self.dim)
    }
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }
}

// ---------------------------------------------------------------------------------------------
// Bedrock

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Titan,
    Cohere,
}

pub const DEFAULT_TITAN: &str = "amazon.titan-embed-text-v2:0";
pub const DEFAULT_COHERE: &str = "cohere.embed-english-v3";
const COHERE_BATCH: usize = 96;
/// Titan caps input at 8k tokens; stay well inside it.
const MAX_INPUT_CHARS: usize = 8_000;

pub fn family_of(model: &str) -> Family {
    if model.contains("cohere") {
        Family::Cohere
    } else {
        Family::Titan
    }
}

#[derive(Debug, Clone)]
pub struct BedrockEmbedder {
    pub model: String,
    pub dim: usize,
    region: String,
    endpoint: Option<String>,
    profile: Option<String>,
    auth: Option<Auth>,
}

impl BedrockEmbedder {
    pub fn new(model: &str, dim: usize, region: &str) -> Self {
        Self {
            model: model.into(),
            dim,
            region: region.into(),
            endpoint: None,
            profile: None,
            auth: None,
        }
    }
    pub fn with_endpoint(mut self, e: impl Into<String>) -> Self {
        self.endpoint = Some(e.into());
        self
    }
    pub fn with_profile(mut self, p: Option<String>) -> Self {
        self.profile = p;
        self
    }
    pub fn with_auth(mut self, a: Auth) -> Self {
        self.auth = Some(a);
        self
    }
    fn family(&self) -> Family {
        family_of(&self.model)
    }
    fn base(&self) -> String {
        match &self.endpoint {
            Some(e) => e.trim_end_matches('/').to_string(),
            None => format!("https://bedrock-runtime.{}.amazonaws.com", self.region),
        }
    }

    /// Request body for a Titan call (one text) or a Cohere call (a batch).
    pub fn request_body(&self, texts: &[&str], query: bool) -> Value {
        match self.family() {
            Family::Titan => {
                let mut b = json!({"inputText": texts.first().copied().unwrap_or("")});
                if self.model.contains("v2") {
                    b["dimensions"] = json!(self.dim);
                    b["normalize"] = json!(true);
                }
                b
            }
            Family::Cohere => json!({
                "texts": texts,
                "input_type": if query { "search_query" } else { "search_document" },
                "truncate": "END",
            }),
        }
    }

    /// Vectors from a response body.
    pub fn parse_response(&self, v: &Value) -> Result<Vec<Vec<f32>>> {
        let floats = |a: &Value| -> Option<Vec<f32>> {
            a.as_array()?
                .iter()
                .map(|x| x.as_f64().map(|f| f as f32))
                .collect()
        };
        let out: Option<Vec<Vec<f32>>> = match self.family() {
            Family::Titan => v.get("embedding").and_then(floats).map(|e| vec![e]),
            Family::Cohere => {
                let e = v.get("embeddings");
                // v3: {"embeddings":[[..]]}; typed responses: {"embeddings":{"float":[[..]]}}
                let arr = e
                    .and_then(|e| e.get("float"))
                    .or(e)
                    .and_then(|a| a.as_array());
                arr.and_then(|a| a.iter().map(floats).collect())
            }
        };
        let mut out = out.ok_or_else(|| anyhow!("unrecognised embedding response shape"))?;
        for e in out.iter_mut() {
            normalize(e);
        }
        Ok(out)
    }

    async fn invoke(&self, client: &reqwest::Client, body: &Value) -> Result<Value> {
        let payload = serde_json::to_vec(body)?;
        let path = format!("/model/{}/invoke", sigv4::uri_encode(&self.model, false));
        let base = self.base();
        let url = format!("{base}{path}");
        let host = {
            let s = base.split_once("://").map(|x| x.1).unwrap_or(&base);
            s.split('/').next().unwrap_or(s).to_string()
        };
        let auth = match &self.auth {
            Some(a) => a.clone(),
            None => creds::resolve(self.profile.as_deref()).await?.auth,
        };
        let mut rb = client
            .post(&url)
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
        let resp = tokio::time::timeout(std::time::Duration::from_secs(30), rb.send())
            .await
            .map_err(|_| anyhow!("embedding request timed out"))?
            .context("embedding request failed")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let t: String = text.chars().take(300).collect();
            bail!("bedrock embeddings {}: {t}", status.as_u16());
        }
        serde_json::from_str(&text).context("embedding response was not JSON")
    }

    async fn embed_async(&self, texts: Vec<String>, query: bool) -> Result<Vec<Vec<f32>>> {
        let client = reqwest::Client::new();
        let texts: Vec<String> = texts
            .into_iter()
            .map(|t| t.chars().take(MAX_INPUT_CHARS).collect())
            .collect();
        let mut out = Vec::with_capacity(texts.len());
        match self.family() {
            Family::Titan => {
                for t in &texts {
                    let r = self
                        .invoke(&client, &self.request_body(&[t], query))
                        .await?;
                    out.extend(self.parse_response(&r)?);
                }
            }
            Family::Cohere => {
                for chunk in texts.chunks(COHERE_BATCH) {
                    let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
                    let r = self
                        .invoke(&client, &self.request_body(&refs, query))
                        .await?;
                    let v = self.parse_response(&r)?;
                    if v.len() != chunk.len() {
                        bail!("expected {} embeddings, got {}", chunk.len(), v.len());
                    }
                    out.extend(v);
                }
            }
        }
        Ok(out)
    }

    fn run(&self, texts: Vec<String>, query: bool) -> Result<Vec<Vec<f32>>> {
        let me = self.clone();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(me.embed_async(texts, query))
        })
        .join()
        .map_err(|_| anyhow!("embedding thread panicked"))?
    }
}

impl Embedder for BedrockEmbedder {
    fn id(&self) -> String {
        match self.family() {
            Family::Titan if self.model.contains("v2") => {
                format!("bedrock:{}:{}", self.model, self.dim)
            }
            _ => format!("bedrock:{}", self.model),
        }
    }
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        self.run(texts.to_vec(), false)
    }
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        self.run(vec![text.to_string()], true)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("embedder returned no vector"))
    }
}

/// Build the configured provider; `None` when embeddings are off. Unknown provider names fall
/// back to the local embedder rather than disabling semantic search.
pub fn from_settings(
    s: &MemorySettings,
    region: Option<&str>,
    profile: Option<&str>,
) -> Option<Arc<dyn Embedder>> {
    let p = s.embedding_provider.trim().to_lowercase();
    let region = s
        .embedding_region
        .clone()
        .or_else(|| region.map(String::from))
        .or_else(|| std::env::var("AWS_REGION").ok())
        .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
        .unwrap_or_else(|| "us-east-1".into());
    let bedrock = |default_model: &str| -> Arc<dyn Embedder> {
        let model = s.embedding_model.clone().unwrap_or(default_model.into());
        let mut e = BedrockEmbedder::new(&model, s.embedding_dim, &region)
            .with_profile(profile.map(String::from));
        if let Some(ep) = &s.embedding_endpoint {
            e = e.with_endpoint(ep.clone());
        }
        Arc::new(e)
    };
    match p.as_str() {
        "off" | "none" | "false" | "disabled" => None,
        "titan" | "bedrock" | "bedrock-titan" => Some(bedrock(DEFAULT_TITAN)),
        "cohere" | "bedrock-cohere" => Some(bedrock(DEFAULT_COHERE)),
        _ => Some(Arc::new(HashEmbedder::new(s.embedding_dim))),
    }
}

/// The embedder for this install (config + env), with the config's region/profile.
pub fn default_embedder() -> Option<Arc<dyn Embedder>> {
    let cfg = crate::config::Config::load_from(&crate::paths::config_file()).unwrap_or_default();
    from_settings(
        &MemorySettings::load(),
        cfg.region.as_deref(),
        cfg.profile.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::bedrock::sigv4::Credentials;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    #[test]
    fn hash_is_deterministic_and_fuzzy() {
        let e = HashEmbedder::new(256);
        let a = e.embed_one("deploy the service");
        assert_eq!(a, e.embed_one("deploy the service"));
        let norm: f32 = a.iter().map(|x| x * x).sum();
        assert!((norm - 1.0).abs() < 1e-4);
        let near = cosine(&a, &e.embed_one("deploys services"));
        let far = cosine(&a, &e.embed_one("banana bread recipe"));
        assert!(near > 0.3, "{near}");
        assert!(far < 0.15, "{far}");
        assert_eq!(e.embed_one("").iter().filter(|x| **x != 0.0).count(), 0);
    }

    #[test]
    fn vec_codec_roundtrips() {
        let v = vec![0.5f32, -1.25, 3.0];
        assert_eq!(decode_vec(&encode_vec(&v)).unwrap(), v);
        assert!(decode_vec("!!").is_none());
        assert!(decode_vec("AAA=").is_none());
    }

    #[test]
    fn request_and_response_shapes() {
        let t = BedrockEmbedder::new(DEFAULT_TITAN, 512, "us-east-1");
        let b = t.request_body(&["hi"], false);
        assert_eq!(b["inputText"], "hi");
        assert_eq!(b["dimensions"], 512);
        assert_eq!(b["normalize"], true);
        let v1 = BedrockEmbedder::new("amazon.titan-embed-text-v1", 512, "r");
        assert!(v1.request_body(&["x"], true).get("dimensions").is_none());
        let c = BedrockEmbedder::new(DEFAULT_COHERE, 0, "us-east-1");
        let b = c.request_body(&["a", "b"], true);
        assert_eq!(b["input_type"], "search_query");
        assert_eq!(b["texts"].as_array().unwrap().len(), 2);
        let r = c
            .parse_response(&json!({"embeddings": {"float": [[3.0, 4.0]]}}))
            .unwrap();
        assert!((r[0][0] - 0.6).abs() < 1e-6);
        assert!(c.parse_response(&json!({"nope": 1})).is_err());
        assert_eq!(t.id(), "bedrock:amazon.titan-embed-text-v2:0:512");
    }

    /// Serves canned bodies to successive connections on a plain thread; records raw requests.
    fn serve(replies: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let reqs = Arc::new(Mutex::new(vec![]));
        let r2 = reqs.clone();
        std::thread::spawn(move || {
            for (status, body) in replies {
                let Ok((mut s, _)) = l.accept() else { return };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = s.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let txt = String::from_utf8_lossy(&buf).to_string();
                    if let Some(i) = txt.find("\r\n\r\n") {
                        let cl = txt[..i]
                            .to_lowercase()
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= i + 4 + cl {
                            break;
                        }
                    }
                }
                r2.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).to_string());
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), reqs)
    }

    fn creds() -> Auth {
        Auth::Sigv4(Credentials {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "secret".into(),
            session_token: None,
        })
    }

    #[test]
    fn titan_via_mock_server() {
        let (url, reqs) = serve(vec![
            (
                200,
                r#"{"embedding":[3.0,4.0],"inputTextTokenCount":2}"#.into(),
            ),
            (200, r#"{"embedding":[0.0,2.0]}"#.into()),
        ]);
        let e = BedrockEmbedder::new(DEFAULT_TITAN, 2, "us-east-1")
            .with_endpoint(url)
            .with_auth(creds());
        let v = e.embed_documents(&["a".into(), "b".into()]).unwrap();
        assert_eq!(v.len(), 2);
        assert!((v[0][0] - 0.6).abs() < 1e-6 && (v[1][1] - 1.0).abs() < 1e-6);
        let r = reqs.lock().unwrap();
        assert_eq!(r.len(), 2);
        assert!(
            r[0].starts_with("POST /model/amazon.titan-embed-text-v2%3A0/invoke"),
            "{}",
            r[0]
        );
        assert!(r[0]
            .to_lowercase()
            .contains("authorization: aws4-hmac-sha256"));
        assert!(r[0].contains("\"inputText\":\"a\""));
    }

    #[test]
    fn cohere_batch_query_type_and_errors() {
        let (url, reqs) = serve(vec![
            (200, r#"{"embeddings":[[1.0,0.0]],"id":"x"}"#.into()),
            (403, r#"{"message":"denied"}"#.into()),
        ]);
        let e = BedrockEmbedder::new(DEFAULT_COHERE, 0, "us-east-1")
            .with_endpoint(url)
            .with_auth(Auth::Bearer("tok".into()));
        let q = e.embed_query("find me").unwrap();
        assert_eq!(q, vec![1.0, 0.0]);
        assert!(reqs.lock().unwrap()[0].contains("search_query"));
        assert!(reqs.lock().unwrap()[0]
            .to_lowercase()
            .contains("authorization: bearer tok"));
        let err = e.embed_documents(&["x".into()]).unwrap_err().to_string();
        assert!(err.contains("403"), "{err}");
    }

    #[test]
    fn provider_selection() {
        let mut s = MemorySettings::default();
        assert_eq!(
            from_settings(&s, None, None).unwrap().id(),
            "local-hash-256"
        );
        s.embedding_provider = "titan".into();
        assert!(from_settings(&s, Some("eu-west-1"), None)
            .unwrap()
            .id()
            .starts_with("bedrock:amazon.titan"));
        s.embedding_provider = "cohere".into();
        assert!(from_settings(&s, None, None)
            .unwrap()
            .id()
            .contains("cohere"));
        s.embedding_provider = "off".into();
        assert!(from_settings(&s, None, None).is_none());
        s.embedding_provider = "weird".into();
        assert!(from_settings(&s, None, None).is_some());
    }
}
