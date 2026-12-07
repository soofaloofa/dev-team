//! Platform-context composition seam (local subset of KiroCrew `platform-context.md`).
//!
//! An edition or companion may contribute a [`SecurityOverlay`]: extra deny patterns for
//! commands and extra redaction regexes. The seam is ADD-only by construction. Overlays are
//! registered through [`register_overlay`] (append-only, no remove/replace API), the effective
//! set is always `baseline UNION overlays`, and [`assert_security_floor`] refuses to boot when
//! the effective set lost a baseline pattern or the contract version does not match.
//! A broken overlay (invalid pattern, unreadable `DEV_TEAM_OVERLAY` file) fails closed: every
//! command is denied with the reason, never silently ignored.
//!
//! Overlay file (`$DEV_TEAM_OVERLAY`, optional):
//! ```toml
//! contract_version = 1
//! [commands]  deny = ["git push --force*", "re:^curl .*evil"]   # same syntax as policy [commands]
//! redact_patterns = ["ACME-[0-9]{8}"]
//! ```
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};

pub const CONTRACT_VERSION: u32 = 1;

/// The only extension surface of the security floor: it can add, never subtract.
pub trait SecurityOverlay: Send + Sync {
    fn name(&self) -> String;
    fn extra_deny_commands(&self) -> Vec<String> {
        vec![]
    }
    fn extra_redact_patterns(&self) -> Vec<String> {
        vec![]
    }
}

/// Overlay backed by an in-memory list (used by tests and embedding code).
pub struct StaticOverlay {
    pub name: String,
    pub deny: Vec<String>,
    pub redact: Vec<String>,
}
impl SecurityOverlay for StaticOverlay {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn extra_deny_commands(&self) -> Vec<String> {
        self.deny.clone()
    }
    fn extra_redact_patterns(&self) -> Vec<String> {
        self.redact.clone()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OverlayFile {
    contract_version: Option<u32>,
    commands: OverlayCommands,
    redact_patterns: Vec<String>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OverlayCommands {
    deny: Vec<String>,
}

/// Overlay parsed from a TOML file. Unknown keys and a contract-version mismatch are errors.
pub struct FileOverlay {
    name: String,
    file: OverlayFile,
}
impl FileOverlay {
    pub fn parse(name: &str, text: &str) -> Result<Self> {
        let file: OverlayFile = toml::from_str(text).map_err(|e| anyhow!("overlay {name}: {e}"))?;
        if let Some(v) = file.contract_version {
            if v != CONTRACT_VERSION {
                return Err(anyhow!(
                    "overlay {name}: contract_version {v} does not match core {CONTRACT_VERSION}"
                ));
            }
        }
        Ok(Self {
            name: name.to_string(),
            file,
        })
    }
}
impl SecurityOverlay for FileOverlay {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn extra_deny_commands(&self) -> Vec<String> {
        self.file.commands.deny.clone()
    }
    fn extra_redact_patterns(&self) -> Vec<String> {
        self.file.redact_patterns.clone()
    }
}

/// The deny-floor authority. `baseline` is the static, un-weakenable set; overlays only add.
/// There is deliberately no method that removes or replaces anything.
pub struct PolicyAuthority {
    baseline: Vec<String>,
    overlays: Vec<Arc<dyn SecurityOverlay>>,
}

impl PolicyAuthority {
    pub fn new(baseline: Vec<String>) -> Self {
        Self {
            baseline,
            overlays: vec![],
        }
    }
    pub fn with_overlay(mut self, o: Arc<dyn SecurityOverlay>) -> Self {
        self.overlays.push(o);
        self
    }
    pub fn overlay_names(&self) -> Vec<String> {
        self.overlays.iter().map(|o| o.name()).collect()
    }
    /// `baseline UNION overlay denies`, de-duplicated, baseline first.
    pub fn effective_deny_patterns(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.baseline
            .iter()
            .cloned()
            .chain(self.overlays.iter().flat_map(|o| o.extra_deny_commands()))
            .filter(|p| seen.insert(p.clone()))
            .collect()
    }
    pub fn effective_redact_patterns(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.overlays
            .iter()
            .flat_map(|o| o.extra_redact_patterns())
            .filter(|p| seen.insert(p.clone()))
            .collect()
    }
    /// Deny reason when `cmd` matches an effective pattern, or when any pattern is invalid
    /// (fail closed).
    pub fn is_denied(&self, cmd: &str) -> Option<String> {
        let simple: Vec<String> = crate::argv::split_simple(cmd)
            .into_iter()
            .map(|w| w.join(" "))
            .collect();
        for p in self.effective_deny_patterns() {
            match crate::governance::CmdPat::new(&p) {
                Ok(pat) => {
                    if pat.is_match(cmd) || simple.iter().any(|s| pat.is_match(s)) {
                        return Some(format!("platform overlay: command matches deny rule `{p}`"));
                    }
                }
                Err(e) => {
                    return Some(format!(
                        "platform overlay: invalid deny pattern `{p}` ({e}); failing closed"
                    ))
                }
            }
        }
        for p in self.effective_redact_patterns() {
            if let Err(e) = regex::Regex::new(&p) {
                return Some(format!(
                    "platform overlay: invalid redact pattern `{p}` ({e}); failing closed"
                ));
            }
        }
        None
    }
}

/// Boot check: contract version matches and the effective set still contains every baseline
/// pattern (a weakening composition fails and boot aborts).
pub fn assert_security_floor(
    a: &PolicyAuthority,
    baseline: &[String],
    contract_version: u32,
) -> Result<()> {
    if contract_version != CONTRACT_VERSION {
        return Err(anyhow!(
            "platform contract version {contract_version} != core {CONTRACT_VERSION}"
        ));
    }
    let eff: BTreeSet<String> = a.effective_deny_patterns().into_iter().collect();
    let missing: Vec<&String> = baseline.iter().filter(|b| !eff.contains(*b)).collect();
    if !missing.is_empty() {
        return Err(anyhow!(
            "security floor weakened; missing baseline: {missing:?}"
        ));
    }
    Ok(())
}

fn registry() -> &'static Mutex<Vec<Arc<dyn SecurityOverlay>>> {
    static R: OnceLock<Mutex<Vec<Arc<dyn SecurityOverlay>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Append an overlay to the process-wide authority. There is no way to remove one.
pub fn register_overlay(o: Arc<dyn SecurityOverlay>) {
    registry().lock().unwrap().push(o);
}

/// Overlay named by `$DEV_TEAM_OVERLAY`, loaded once. `Err` carries the fail-closed reason.
fn env_overlay() -> &'static Result<Option<Arc<dyn SecurityOverlay>>, String> {
    static E: OnceLock<Result<Option<Arc<dyn SecurityOverlay>>, String>> = OnceLock::new();
    E.get_or_init(|| {
        let Ok(path) = std::env::var("DEV_TEAM_OVERLAY") else {
            return Ok(None);
        };
        if path.trim().is_empty() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("platform overlay {path}: unreadable ({e}); failing closed"))?;
        let o = FileOverlay::parse(&path, &text).map_err(|e| format!("{e}; failing closed"))?;
        Ok(Some(Arc::new(o) as Arc<dyn SecurityOverlay>))
    })
}

/// Authority composed from the registered overlays plus the environment overlay file.
/// `Err` is a fail-closed reason.
pub fn authority() -> Result<PolicyAuthority, String> {
    let mut overlays: Vec<Arc<dyn SecurityOverlay>> = vec![];
    match env_overlay() {
        Ok(Some(o)) => overlays.push(o.clone()),
        Ok(None) => {}
        Err(e) => return Err(e.clone()),
    }
    overlays.extend(registry().lock().unwrap().iter().cloned());
    compose(vec![], overlays, CONTRACT_VERSION)
}

/// Build the authority and enforce the security floor (baseline survives, contract matches).
/// A violation is a fail-closed reason.
fn compose(
    baseline: Vec<String>,
    overlays: Vec<Arc<dyn SecurityOverlay>>,
    contract_version: u32,
) -> Result<PolicyAuthority, String> {
    let mut a = PolicyAuthority::new(baseline.clone());
    for o in overlays {
        a = a.with_overlay(o);
    }
    assert_security_floor(&a, &baseline, contract_version)
        .map_err(|e| format!("platform security floor: {e}; failing closed"))?;
    Ok(a)
}

/// Deny reason for a command from the platform seam, if any.
pub fn deny_command(cmd: &str) -> Option<String> {
    match authority() {
        Ok(a) => a.is_denied(cmd),
        Err(e) => Some(e),
    }
}

/// Extra redaction patterns contributed by overlays.
pub fn redact_patterns() -> Vec<String> {
    authority()
        .map(|a| a.effective_redact_patterns())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn so(deny: &[&str], redact: &[&str]) -> Arc<dyn SecurityOverlay> {
        Arc::new(StaticOverlay {
            name: "t".into(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
            redact: redact.iter().map(|s| s.to_string()).collect(),
        })
    }

    #[test]
    fn overlay_only_adds_to_baseline() {
        let a = PolicyAuthority::new(vec!["rm -rf*".into()])
            .with_overlay(so(&["git push --force*", "rm -rf*"], &[]));
        assert_eq!(
            a.effective_deny_patterns(),
            vec!["rm -rf*".to_string(), "git push --force*".to_string()]
        );
        assert!(a.is_denied("git push --force origin").is_some());
        assert!(a.is_denied("rm -rf /tmp/x").is_some());
        assert!(a.is_denied("ls").is_none());
        assert!(assert_security_floor(&a, &["rm -rf*".to_string()], CONTRACT_VERSION).is_ok());
    }

    #[test]
    fn floor_check_rejects_missing_baseline_and_wrong_contract() {
        let a = PolicyAuthority::new(vec![]);
        assert!(assert_security_floor(&a, &["x*".to_string()], CONTRACT_VERSION).is_err());
        assert!(assert_security_floor(&a, &[], CONTRACT_VERSION + 1).is_err());
    }

    #[test]
    fn invalid_pattern_fails_closed() {
        let a = PolicyAuthority::new(vec![]).with_overlay(so(&["re:("], &[]));
        assert!(a.is_denied("ls").unwrap().contains("failing closed"));
        let b = PolicyAuthority::new(vec![]).with_overlay(so(&[], &["("]));
        assert!(b.is_denied("ls").is_some());
    }

    #[test]
    fn file_overlay_parses_and_rejects_unknown_keys_and_version() {
        let o = FileOverlay::parse(
            "f",
            "contract_version=1\nredact_patterns=[\"ACME-[0-9]+\"]\n[commands]\ndeny=[\"foo*\"]\n",
        )
        .unwrap();
        assert_eq!(o.extra_deny_commands(), vec!["foo*"]);
        assert_eq!(o.extra_redact_patterns(), vec!["ACME-[0-9]+"]);
        assert!(FileOverlay::parse("f", "allow=[\"x\"]\n").is_err());
        assert!(FileOverlay::parse("f", "contract_version=9\n").is_err());
    }

    #[test]
    fn registry_is_append_only_and_feeds_deny_and_redact() {
        register_overlay(so(&["zzplatformdeny*"], &["PLAT-[0-9]{4}"]));
        assert!(deny_command("zzplatformdeny now").is_some());
        assert!(redact_patterns().contains(&"PLAT-[0-9]{4}".to_string()));
        register_overlay(so(&["yyplatformdeny*"], &[]));
        assert!(deny_command("zzplatformdeny now").is_some());
        assert!(deny_command("yyplatformdeny now").is_some());
    }

    #[test]
    fn compose_enforces_floor_and_contract() {
        let a = compose(
            vec!["rm -rf*".into()],
            vec![so(&["x*"], &[])],
            CONTRACT_VERSION,
        )
        .unwrap();
        assert!(a.is_denied("rm -rf /").is_some());
        let e = compose(vec![], vec![], CONTRACT_VERSION + 1).err().unwrap();
        assert!(e.contains("failing closed"));
    }
}
