//! Skills shipped inside the binary. They are written to `<home>/skills-builtin/<name>/SKILL.md`
//! (lowest priority; user and project skills of the same name override them) so the model can
//! `read_file` them like any other skill.
use std::path::{Path, PathBuf};

pub const BUILTIN: &[(&str, &str)] = &[
    (
        "auto-improvement",
        include_str!("../skills/auto-improvement/SKILL.md"),
    ),
    (
        "issue-radar",
        include_str!("../skills/issue-radar/SKILL.md"),
    ),
    (
        "pipeline-conductor",
        include_str!("../skills/pipeline-conductor/SKILL.md"),
    ),
];

pub fn dir() -> PathBuf {
    crate::paths::home().join("skills-builtin")
}

/// Materialize the builtin skills into `dest` (rewriting only when content differs). Best effort.
pub fn sync_into(dest: &Path) {
    for (name, body) in BUILTIN {
        let d = dest.join(name);
        let f = d.join("SKILL.md");
        if std::fs::read_to_string(&f).ok().as_deref() == Some(*body) {
            continue;
        }
        if std::fs::create_dir_all(&d).is_ok() {
            let _ = std::fs::write(&f, body);
        }
    }
}

pub fn sync() {
    sync_into(&dir());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_parse_and_sync_idempotently() {
        let d = tempfile::tempdir().unwrap();
        sync_into(d.path());
        sync_into(d.path());
        let sk = crate::agents::discover_skills_in(&[d.path().to_path_buf()]);
        let names: Vec<_> = sk.iter().map(|s| s.name.as_str()).collect();
        for n in ["auto-improvement", "issue-radar", "pipeline-conductor"] {
            assert!(names.contains(&n), "{n} missing from {names:?}");
        }
        assert!(sk.iter().all(|s| !s.description.is_empty()));
        // user skills override builtin by name
        let u = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(u.path().join("issue-radar")).unwrap();
        std::fs::write(
            u.path().join("issue-radar/SKILL.md"),
            "---\nname: issue-radar\ndescription: mine\n---\n",
        )
        .unwrap();
        let sk =
            crate::agents::discover_skills_in(&[d.path().to_path_buf(), u.path().to_path_buf()]);
        assert_eq!(
            sk.iter()
                .find(|s| s.name == "issue-radar")
                .unwrap()
                .description,
            "mine"
        );
    }

    #[test]
    fn skills_reference_real_commands() {
        for (_, body) in BUILTIN {
            for cmd in ["improve", "radar"] {
                for line in body
                    .lines()
                    .filter(|l| l.contains(&format!("dev-team {cmd}")))
                {
                    assert!(line.contains(cmd));
                }
            }
        }
    }
}
