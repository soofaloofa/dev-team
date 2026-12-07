//! Cheap pre-checks for cron jobs (`cron add --probe SPEC`): decide whether a model turn is worth
//! spending. `work-ledger` wakes while the job's own session ledger has open items;
//! `gh-pr:owner/repo#N` (or a PR URL) reuses the monitor's PR probe and interrupt controller.
use crate::cron::{Job, ProbeVerdict};
use crate::irq::{self, Outcome};

pub fn evaluate(job: &Job) -> ProbeVerdict {
    let Some(spec) = job.probe.as_deref() else {
        return ProbeVerdict::Fallback;
    };
    match spec.split_once(':') {
        None if spec == "work-ledger" => work_ledger(&job.id, job.persistent_session),
        Some(("gh-pr", target)) => gh_pr(job, target),
        _ => {
            tracing::warn!("cron {}: unknown probe '{spec}'", job.id);
            ProbeVerdict::Fallback
        }
    }
}

/// Open ledger items in the job's own persistent session.
pub fn work_ledger(job_id: &str, persistent: bool) -> ProbeVerdict {
    work_ledger_in(&crate::paths::sessions_dir(), job_id, persistent)
}

pub fn work_ledger_in(root: &std::path::Path, job_id: &str, persistent: bool) -> ProbeVerdict {
    if !persistent {
        return ProbeVerdict::Fallback;
    }
    let store = crate::store::ledger::LedgerStore::new(root);
    let st = store.read(&format!("cron-{job_id}"));
    if !st.has_content() {
        return ProbeVerdict::Quiet("no ledger".into());
    }
    if st.is_terminal() {
        return ProbeVerdict::Terminal(format!(
            "The work ledger reached a terminal phase ({}); wrap up and report.",
            st.phase
        ));
    }
    let snap = st.snapshot();
    if snap.is_empty() {
        ProbeVerdict::Quiet("ledger has nothing open".into())
    } else {
        ProbeVerdict::Wake(snap)
    }
}

fn gh_pr(job: &Job, target: &str) -> ProbeVerdict {
    let (repo, pr) = match crate::gh_pr::parse_pr_ref(target, None) {
        Ok((Some(r), n)) => (r, n),
        _ => {
            tracing::warn!("cron {}: bad gh-pr probe target '{target}'", job.id);
            return ProbeVerdict::Fallback;
        }
    };
    let msg = serde_json::json!({"repo": repo, "pr": pr, "host": ""}).to_string();
    let mut probe = crate::gh_pr::PrWatchProbe::new(std::sync::Arc::new(crate::gh_pr::ProcessGh));
    let v = irq::poll(&format!("cron-{}", job.id), &msg, &mut probe);
    match v.outcome {
        Outcome::Quiet => ProbeVerdict::Quiet(v.body),
        Outcome::Wake => ProbeVerdict::Wake(v.body),
        Outcome::Terminal => ProbeVerdict::Terminal(v.body),
        Outcome::Fallback => ProbeVerdict::Fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ledger::{LedgerStore, Update};

    #[test]
    fn ledger_probe_quiet_without_ledger_and_wakes_with_open_items() {
        let d = tempfile::tempdir().unwrap();
        assert!(matches!(
            work_ledger_in(d.path(), "j1", true),
            ProbeVerdict::Quiet(_)
        ));
        assert_eq!(
            work_ledger_in(d.path(), "j1", false),
            ProbeVerdict::Fallback
        );
        let st = LedgerStore::new(d.path());
        st.record(
            "cron-j1",
            Update {
                goal: Some("ship it".into()),
                next: Some("run the tests".into()),
                ..Default::default()
            },
        )
        .unwrap();
        match work_ledger_in(d.path(), "j1", true) {
            ProbeVerdict::Wake(b) => assert!(b.contains("ship it")),
            o => panic!("{o:?}"),
        }
    }
}
