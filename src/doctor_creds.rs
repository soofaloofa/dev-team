//! `doctor` Credentials section: which credential sources exist on this machine, without ever
//! reading a secret value. Only file presence, profile *names* and the *presence* of a
//! `credential_process` key are reported.
use crate::doctor_extra::{Lv, Row};
use std::path::Path;

fn row(level: Lv, name: &str, detail: impl Into<String>) -> Row {
    Row {
        level,
        name: format!("credentials/{name}"),
        detail: detail.into(),
        fix: None,
    }
}

/// Profile names (`[default]`, `[profile x]`) and whether any carries `credential_process`.
pub fn parse_aws_config(text: &str) -> (Vec<String>, bool) {
    let mut names = vec![];
    let mut process = false;
    for line in text.lines() {
        let t = line.trim();
        if let Some(h) = t.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            let h = h.trim();
            if h == "default" {
                names.push("default".to_string());
            } else if let Some(n) = h.strip_prefix("profile ") {
                names.push(n.trim().to_string());
            }
        } else if t.split('=').next().map(str::trim) == Some("credential_process") {
            process = true;
        }
    }
    (names, process)
}

/// Rows for a given home directory and environment lookup (testable).
pub fn collect_for(home: Option<&Path>, env: &dyn Fn(&str) -> Option<String>) -> Vec<Row> {
    let mut v = vec![];
    let Some(home) = home else {
        v.push(row(Lv::Warn, "aws", "no home directory"));
        return v;
    };
    let cfg = home.join(".aws").join("config");
    match std::fs::read_to_string(&cfg) {
        Ok(t) => {
            let (names, process) = parse_aws_config(&t);
            v.push(row(
                Lv::Ok,
                "aws_config",
                format!(
                    "{} present; profiles: {}{}",
                    cfg.display(),
                    if names.is_empty() {
                        "none".into()
                    } else {
                        names.join(", ")
                    },
                    if process {
                        "; credential_process configured"
                    } else {
                        ""
                    }
                ),
            ));
        }
        Err(_) => v.push(row(Lv::Ok, "aws_config", "no ~/.aws/config")),
    }
    let creds = home.join(".aws").join("credentials");
    v.push(row(
        if creds.exists() { Lv::Warn } else { Lv::Ok },
        "aws_credentials",
        if creds.exists() {
            "~/.aws/credentials holds long-lived keys (not read); prefer SSO or a credential_process"
        } else {
            "no ~/.aws/credentials file"
        },
    ));
    let bearer = env("AWS_BEARER_TOKEN_BEDROCK").is_some_and(|v| !v.is_empty());
    let keys = env("AWS_ACCESS_KEY_ID").is_some_and(|v| !v.is_empty());
    v.push(row(
        Lv::Ok,
        "aws_env",
        format!(
            "bearer token: {}; access key env: {}",
            if bearer { "set" } else { "unset" },
            if keys { "set" } else { "unset" }
        ),
    ));
    let ccache = env("KRB5CCNAME").filter(|v| !v.is_empty());
    v.push(row(
        Lv::Ok,
        "kerberos",
        match ccache {
            Some(c) => format!(
                "ticket cache configured ({})",
                c.split(':').next_back().unwrap_or("")
            ),
            None => "no KRB5CCNAME".into(),
        },
    ));
    v
}

pub fn collect(env: &dyn Fn(&str) -> Option<String>) -> Vec<Row> {
    collect_for(dirs::home_dir().as_deref(), env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_presence_never_values() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(".aws")).unwrap();
        std::fs::write(
            d.path().join(".aws/config"),
            "[default]\nregion=us-east-1\n[profile dev]\ncredential_process = /bin/get-creds --secret hunter2\n",
        )
        .unwrap();
        std::fs::write(
            d.path().join(".aws/credentials"),
            "aws_secret_access_key=ZZZSECRETZZZ\n",
        )
        .unwrap();
        let rows = collect_for(Some(d.path()), &|k| {
            (k == "AWS_ACCESS_KEY_ID").then(|| "AKIAXXXX".into())
        });
        let text = rows
            .iter()
            .map(|r| format!("{} {}", r.name, r.detail))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("default, dev") && text.contains("credential_process configured"));
        assert!(text.contains("access key env: set"));
        assert!(
            !text.contains("hunter2") && !text.contains("ZZZSECRET") && !text.contains("AKIAXXXX")
        );
        assert!(rows
            .iter()
            .any(|r| r.name.ends_with("aws_credentials") && r.level == Lv::Warn));
    }
}
