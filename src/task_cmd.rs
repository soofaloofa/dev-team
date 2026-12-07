//! Helpers of the `task` CLI: the approval prompt on a terminal and the notification sink.
use crate::notify::{NewNote, Notifier, Priority};
use crate::taskrunner::{ApprovalFn, NotifyFn, Step};
use std::sync::Arc;

/// Ask on the terminal whether a gated step may run (`y` approves; anything else denies).
pub fn tty_approval() -> ApprovalFn {
    Arc::new(|step: Step| {
        Box::pin(async move {
            eprintln!(
                "\n[task] step {} '{}' needs approval:\n  {}",
                step.n,
                step.title,
                step.instructions.lines().next().unwrap_or("")
            );
            eprint!("[task] run it? [y/N] ");
            tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).is_ok()
                    && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
            })
            .await
            .unwrap_or(false)
        })
    })
}

/// `--yes`: every gate is approved.
pub fn approve_all() -> ApprovalFn {
    Arc::new(|_| Box::pin(async { true }))
}

/// Milestones go to the notification inbox; failures are critical.
pub fn notifier() -> NotifyFn {
    notifier_into(Arc::new(Notifier::from_env()))
}

/// [`notifier`] over a given inbox.
pub fn notifier_into(n: Arc<Notifier>) -> NotifyFn {
    Arc::new(move |title: &str, body: &str, failure: bool| {
        let _ = n.emit(NewNote {
            source: "task".into(),
            title: title.into(),
            body: body.into(),
            priority: if failure {
                Priority::Critical
            } else {
                Priority::Passive
            },
            ..Default::default()
        });
    })
}
