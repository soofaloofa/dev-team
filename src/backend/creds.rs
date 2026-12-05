//! Credential resolution for Bedrock: bearer token, env keys, or `aws configure export-credentials`.
use super::sigv4::Credentials;
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    Bearer(String),
    Sigv4(Credentials),
}

/// Credentials plus optional expiry (for refresh).
#[derive(Debug, Clone)]
pub struct Resolved {
    pub auth: Auth,
    pub expires: Option<DateTime<Utc>>,
}

impl Resolved {
    pub fn is_fresh(&self) -> bool {
        match self.expires {
            Some(e) => e - Duration::minutes(5) > Utc::now(),
            None => true,
        }
    }
}

fn nonempty(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.trim().is_empty())
}

/// Pure env-based resolution (testable): takes a lookup function.
pub fn from_env_with(get: &dyn Fn(&str) -> Option<String>) -> Option<Resolved> {
    if let Some(t) = nonempty(get("AWS_BEARER_TOKEN_BEDROCK")) {
        return Some(Resolved {
            auth: Auth::Bearer(t.trim().to_string()),
            expires: None,
        });
    }
    let ak = nonempty(get("AWS_ACCESS_KEY_ID"))?;
    let sk = nonempty(get("AWS_SECRET_ACCESS_KEY"))?;
    Some(Resolved {
        auth: Auth::Sigv4(Credentials {
            access_key: ak,
            secret_key: sk,
            session_token: nonempty(get("AWS_SESSION_TOKEN")),
        }),
        expires: None,
    })
}

pub fn from_env() -> Option<Resolved> {
    from_env_with(&|k| std::env::var(k).ok())
}

/// Parse the JSON emitted by `aws configure export-credentials --format process`.
pub fn parse_export_credentials(json: &str) -> Result<Resolved> {
    let v: serde_json::Value =
        serde_json::from_str(json).context("invalid export-credentials JSON")?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let ak = s("AccessKeyId").ok_or_else(|| anyhow!("export-credentials: missing AccessKeyId"))?;
    let sk = s("SecretAccessKey")
        .ok_or_else(|| anyhow!("export-credentials: missing SecretAccessKey"))?;
    let expires = s("Expiration")
        .and_then(|e| DateTime::parse_from_rfc3339(&e).ok())
        .map(|d| d.with_timezone(&Utc));
    Ok(Resolved {
        auth: Auth::Sigv4(Credentials {
            access_key: ak,
            secret_key: sk,
            session_token: s("SessionToken"),
        }),
        expires,
    })
}

/// Shell out to the AWS CLI (handles SSO, assume-role, etc.).
pub async fn from_aws_cli(profile: Option<&str>) -> Result<Resolved> {
    let mut cmd = tokio::process::Command::new("aws");
    cmd.args(["configure", "export-credentials", "--format", "process"]);
    if let Some(p) = profile {
        cmd.args(["--profile", p]);
    }
    cmd.stdin(std::process::Stdio::null());
    let out = cmd
        .output()
        .await
        .context("failed to run `aws configure export-credentials` (is the AWS CLI installed?)")?;
    if !out.status.success() {
        return Err(anyhow!(
            "aws configure export-credentials failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_export_credentials(&String::from_utf8_lossy(&out.stdout))
}

/// Full chain: env (bearer, then keys) then AWS CLI. `profile` falls back to `AWS_PROFILE`.
pub async fn resolve(profile: Option<&str>) -> Result<Resolved> {
    if let Some(r) = from_env() {
        return Ok(r);
    }
    let env_profile = std::env::var("AWS_PROFILE").ok();
    let p = profile.or(env_profile.as_deref());
    from_aws_cli(p).await.map_err(|e| {
        anyhow!("no AWS credentials: set AWS_BEARER_TOKEN_BEDROCK or AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, or configure the AWS CLI ({e})")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn bearer_wins() {
        let r = from_env_with(&env(&[
            ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
            ("AWS_ACCESS_KEY_ID", "a"),
            ("AWS_SECRET_ACCESS_KEY", "b"),
        ]))
        .unwrap();
        assert_eq!(r.auth, Auth::Bearer("tok".into()));
    }

    #[test]
    fn env_keys() {
        let r = from_env_with(&env(&[
            ("AWS_ACCESS_KEY_ID", "a"),
            ("AWS_SECRET_ACCESS_KEY", "b"),
            ("AWS_SESSION_TOKEN", "t"),
        ]))
        .unwrap();
        assert_eq!(
            r.auth,
            Auth::Sigv4(Credentials {
                access_key: "a".into(),
                secret_key: "b".into(),
                session_token: Some("t".into())
            })
        );
        assert!(from_env_with(&env(&[("AWS_ACCESS_KEY_ID", "a")])).is_none());
    }

    #[test]
    fn parses_export() {
        let j = r#"{"Version":1,"AccessKeyId":"AK","SecretAccessKey":"SK","SessionToken":"ST","Expiration":"2000-01-01T00:00:00+00:00"}"#;
        let r = parse_export_credentials(j).unwrap();
        assert!(!r.is_fresh());
        match r.auth {
            Auth::Sigv4(c) => assert_eq!(c.session_token.as_deref(), Some("ST")),
            _ => panic!(),
        }
        assert!(parse_export_credentials("{}").is_err());
    }
}
