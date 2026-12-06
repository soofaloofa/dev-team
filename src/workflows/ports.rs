//! Host ports a workflow can reach beyond agents: cross-run state, cron self-scheduling, local
//! notifications and human approval. The runner only sees the [`Ports`] trait, so tests (and other
//! hosts) substitute their own.
use crate::store::atomic_write;
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::path::PathBuf;

#[async_trait]
pub trait Ports: Send + Sync {
    /// Cross-run key/value state, namespaced per workflow.
    async fn state_get(&self, workflow: &str, key: &str) -> Result<Option<Value>>;
    async fn state_set(&self, workflow: &str, key: &str, value: Value) -> Result<()>;
    /// Idempotently make sure a recurring job runs `workflow` on `schedule`; returns the job id.
    async fn cron_ensure(
        &self,
        workflow: &str,
        schedule: &str,
        timezone: Option<&str>,
        command: Option<&str>,
    ) -> Result<String>;
    async fn notify(&self, workflow: &str, title: &str, body: &str, priority: &str) -> Result<()>;
    /// Ask a person; `false` when no one can answer.
    async fn approve(&self, workflow: &str, prompt: &str) -> Result<bool>;
}

/// The default ports: JSON state file under the workflows home, the cron store, the notification
/// inbox, and a yes/no prompt on a terminal (or auto-yes / auto-no).
pub struct LocalPorts {
    pub home: PathBuf,
    pub cron: crate::cron::CronStore,
    pub notifier: crate::notify::Notifier,
    pub cwd: PathBuf,
    /// `Some(b)` answers every approval with `b`; `None` asks on the terminal (denying when
    /// stdin is not a terminal).
    pub auto_approve: Option<bool>,
}

impl LocalPorts {
    pub fn default_location(cwd: PathBuf, auto_approve: Option<bool>) -> Self {
        Self {
            home: crate::paths::home().join("workflows"),
            cron: crate::cron::CronStore::new(crate::paths::cron_file()),
            notifier: crate::notify::Notifier::from_env(),
            cwd,
            auto_approve,
        }
    }

    fn state_path(&self, workflow: &str) -> Result<PathBuf> {
        if workflow.is_empty()
            || !workflow
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid workflow name `{workflow}`");
        }
        Ok(self.home.join("state").join(format!("{workflow}.json")))
    }

    fn load_state(&self, workflow: &str) -> Result<Map<String, Value>> {
        let p = self.state_path(workflow)?;
        match std::fs::read_to_string(&p) {
            Ok(s) => Ok(serde_json::from_str::<Value>(&s)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
        }
    }
}

#[async_trait]
impl Ports for LocalPorts {
    async fn state_get(&self, workflow: &str, key: &str) -> Result<Option<Value>> {
        Ok(self.load_state(workflow)?.get(key).cloned())
    }

    async fn state_set(&self, workflow: &str, key: &str, value: Value) -> Result<()> {
        let p = self.state_path(workflow)?;
        let _g = crate::store::FileLock::acquire(&p)?;
        let mut m = self.load_state(workflow)?;
        m.insert(key.to_string(), value);
        atomic_write(
            &p,
            serde_json::to_string_pretty(&Value::Object(m))?.as_bytes(),
        )
    }

    async fn cron_ensure(
        &self,
        workflow: &str,
        schedule: &str,
        timezone: Option<&str>,
        command: Option<&str>,
    ) -> Result<String> {
        let cmd = command
            .map(String::from)
            .unwrap_or_else(|| format!("dev-team workflow run {workflow}"));
        let existing = self
            .cron
            .list()?
            .into_iter()
            .find(|j| j.command.as_deref() == Some(&cmd));
        if let Some(j) = existing {
            let tz_same = timezone.is_none() || j.timezone.as_deref() == timezone;
            if j.schedule != schedule.trim() || !tz_same {
                self.cron.update_job(
                    &j.id,
                    crate::cron::JobPatch {
                        schedule: Some(schedule.trim().to_string()),
                        timezone: timezone.map(String::from),
                        ..Default::default()
                    },
                )?;
            }
            return Ok(j.id);
        }
        let j = self.cron.add(crate::cron::NewJob {
            schedule: schedule.trim().to_string(),
            command: Some(cmd),
            prompt: String::new(),
            cwd: Some(self.cwd.clone()),
            timezone: timezone.map(String::from),
            ..Default::default()
        })?;
        Ok(j.id)
    }

    async fn notify(&self, workflow: &str, title: &str, body: &str, priority: &str) -> Result<()> {
        let priority = crate::notify::Priority::parse(priority).map_err(|e| anyhow!("{e}"))?;
        self.notifier
            .emit_all(crate::notify::NewNote {
                source: format!("workflow:{workflow}"),
                title: title.to_string(),
                body: body.to_string(),
                priority,
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    async fn approve(&self, _workflow: &str, prompt: &str) -> Result<bool> {
        if let Some(b) = self.auto_approve {
            return Ok(b);
        }
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return Ok(false);
        }
        let prompt = prompt.to_string();
        tokio::task::spawn_blocking(move || {
            eprint!("{prompt} [y/N] ");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok();
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        })
        .await
        .map_err(|e| anyhow!("{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ports(d: &std::path::Path) -> LocalPorts {
        LocalPorts {
            home: d.join("wf"),
            cron: crate::cron::CronStore::new(d.join("cron.json")),
            notifier: crate::notify::Notifier::new(d.join("inbox.jsonl")),
            cwd: d.to_path_buf(),
            auto_approve: Some(true),
        }
    }

    #[tokio::test]
    async fn state_roundtrips_and_is_namespaced() {
        let d = tempfile::tempdir().unwrap();
        let p = ports(d.path());
        assert_eq!(p.state_get("a", "k").await.unwrap(), None);
        p.state_set("a", "k", json!(["x"])).await.unwrap();
        p.state_set("a", "j", json!(1)).await.unwrap();
        assert_eq!(p.state_get("a", "k").await.unwrap(), Some(json!(["x"])));
        assert_eq!(p.state_get("b", "k").await.unwrap(), None);
        assert!(p.state_get("../x", "k").await.is_err());
    }

    #[tokio::test]
    async fn cron_ensure_is_idempotent_and_updates_schedule() {
        let d = tempfile::tempdir().unwrap();
        let p = ports(d.path());
        let a = p
            .cron_ensure("triage", "0 9 * * *", Some("utc"), None)
            .await
            .unwrap();
        let b = p
            .cron_ensure("triage", "0 9 * * *", Some("utc"), None)
            .await
            .unwrap();
        assert_eq!(a, b);
        assert_eq!(p.cron.list().unwrap().len(), 1);
        let c = p
            .cron_ensure("triage", "0 10 * * *", Some("utc"), None)
            .await
            .unwrap();
        assert_eq!(a, c);
        let jobs = p.cron.list().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].schedule, "0 10 * * *");
        assert_eq!(
            jobs[0].command.as_deref(),
            Some("dev-team workflow run triage")
        );
        assert!(p
            .cron_ensure("triage", "garbage", None, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn notify_lands_in_inbox_and_approval_follows_policy() {
        let d = tempfile::tempdir().unwrap();
        let p = ports(d.path());
        p.notify("triage", "Digest", "3 P1", "default")
            .await
            .unwrap();
        let notes = p.notifier.list(false).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].source, "workflow:triage");
        assert!(p.approve("w", "go?").await.unwrap());
        let mut p2 = ports(d.path());
        p2.auto_approve = Some(false);
        assert!(!p2.approve("w", "go?").await.unwrap());
    }
}
