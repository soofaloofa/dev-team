//! `dev-team audit verify|tail`: inspect the tamper-evident security event log.
use crate::store::sel::Sel;
use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum AuditCmd {
    /// Verify the SEL hash chain across the live log and rotated segments (exit 1 if tampered).
    Verify,
    /// Show the most recent security events.
    Tail {
        #[arg(long, short, default_value_t = 20)]
        lines: usize,
        /// Raw JSON lines instead of the summary view.
        #[arg(long)]
        json: bool,
    },
}

pub fn render_event(e: &crate::store::sel::SecurityEvent) -> String {
    let mut s = format!(
        "{} {:<16} {:<10} {}",
        e.timestamp, e.event_type, e.outcome, e.operation
    );
    if !e.resources.is_empty() {
        s.push_str(&format!("  {}", e.resources));
    }
    if !e.error.is_empty() {
        s.push_str(&format!("  ({})", e.error));
    }
    s
}

pub fn run(sel: &Sel, cmd: AuditCmd) -> Result<String> {
    match cmd {
        AuditCmd::Verify => {
            let v = sel.verify()?;
            if v.intact() {
                Ok(format!(
                    "Audit log intact: {} entries across {} closed segment(s) + live log.",
                    v.entries, v.segments
                ))
            } else {
                let mut out = format!(
                    "Audit log TAMPERED or unverifiable ({} problem(s)):\n",
                    v.problems.len()
                );
                for p in &v.problems {
                    out.push_str(&format!("  - {p}\n"));
                }
                anyhow::bail!("{}", out.trim_end())
            }
        }
        AuditCmd::Tail { lines, json } => {
            let evs = sel.recent(lines)?;
            Ok(evs
                .iter()
                .map(|e| {
                    if json {
                        serde_json::to_string(e).unwrap_or_default()
                    } else {
                        render_event(e)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sel::SecurityEvent;

    #[test]
    fn verify_and_tail_commands() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        assert!(run(&s, AuditCmd::Verify).unwrap().contains("intact"));
        s.append(SecurityEvent::new("tool_invocation", "bash", "allow"))
            .unwrap();
        let tail = run(
            &s,
            AuditCmd::Tail {
                lines: 5,
                json: false,
            },
        )
        .unwrap();
        assert!(tail.contains("bash"));
        let j = run(
            &s,
            AuditCmd::Tail {
                lines: 5,
                json: true,
            },
        )
        .unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&j).is_ok());
        let raw = std::fs::read_to_string(s.live_path()).unwrap();
        std::fs::write(s.live_path(), raw.replace("bash", "zsh")).unwrap();
        let e = run(&s, AuditCmd::Verify).unwrap_err().to_string();
        assert!(e.contains("TAMPERED"));
    }
}
