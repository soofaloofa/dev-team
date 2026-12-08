//! Skills shipped inside the binary. They are written to `<home>/skills-builtin/<name>/SKILL.md`
//! (lowest priority; user and project skills of the same name override them) so the model can
//! `read_file` them like any other skill.
use std::path::{Path, PathBuf};

pub const BUILTIN: &[(&str, &str)] = &[
    (
        "auto-improvement",
        include_str!("../skills/auto-improvement/SKILL.md"),
    ),
    ("best-of-n", include_str!("../skills/best-of-n/SKILL.md")),
    (
        "browser-auth",
        include_str!("../skills/browser-auth/SKILL.md"),
    ),
    (
        "browser-recording",
        include_str!("../skills/browser-recording/SKILL.md"),
    ),
    (
        "explain-for",
        include_str!("../skills/explain-for/SKILL.md"),
    ),
    (
        "find-sources",
        include_str!("../skills/find-sources/SKILL.md"),
    ),
    ("five-whys", include_str!("../skills/five-whys/SKILL.md")),
    (
        "goal-conductor",
        include_str!("../skills/goal-conductor/SKILL.md"),
    ),
    (
        "issue-radar",
        include_str!("../skills/issue-radar/SKILL.md"),
    ),
    (
        "llm-council",
        include_str!("../skills/llm-council/SKILL.md"),
    ),
    (
        "ops-mission-control",
        include_str!("../skills/ops-mission-control/SKILL.md"),
    ),
    (
        "pipeline-conductor",
        include_str!("../skills/pipeline-conductor/SKILL.md"),
    ),
    (
        "session-summaries",
        include_str!("../skills/session-summaries/SKILL.md"),
    ),
    ("web-browse", include_str!("../skills/web-browse/SKILL.md")),
];

/// Supporting files shipped beside a skill: (skill, path relative to the skill dir, content).
pub const FILES: &[(&str, &str, &str)] = &[(
    "five-whys",
    "scripts/five_whys.py",
    include_str!("../skills/five-whys/scripts/five_whys.py"),
)];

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
    for (skill, rel, body) in FILES {
        let f = dest.join(skill).join(rel);
        if std::fs::read_to_string(&f).ok().as_deref() == Some(*body) {
            continue;
        }
        if let Some(p) = f.parent() {
            if std::fs::create_dir_all(p).is_ok() {
                let _ = std::fs::write(&f, body);
            }
        }
    }
}

pub fn sync() {
    sync_into(&dir());
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPECTED: &[&str] = &[
        "auto-improvement",
        "best-of-n",
        "browser-auth",
        "browser-recording",
        "explain-for",
        "find-sources",
        "five-whys",
        "goal-conductor",
        "issue-radar",
        "llm-council",
        "ops-mission-control",
        "pipeline-conductor",
        "session-summaries",
        "web-browse",
    ];

    #[test]
    fn builtins_parse_and_sync_idempotently() {
        let d = tempfile::tempdir().unwrap();
        sync_into(d.path());
        sync_into(d.path());
        let sk = crate::agents::discover_skills_in(&[d.path().to_path_buf()]);
        let names: Vec<_> = sk.iter().map(|s| s.name.as_str()).collect();
        for n in EXPECTED {
            assert!(names.contains(n), "{n} missing from {names:?}");
        }
        assert!(BUILTIN.len() >= EXPECTED.len());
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
    fn frontmatter_name_matches_the_directory_and_nothing_names_the_source_product() {
        for (name, body) in BUILTIN {
            let (n, d) = crate::agents::parse_frontmatter(body);
            assert_eq!(n.as_deref(), Some(*name), "frontmatter name of {name}");
            if !EXPECTED.contains(name) {
                continue; // other streams' skills are checked by their own tests
            }
            assert!(
                d.is_some_and(|d| d.len() > 20),
                "{name} needs a real description"
            );
            let lower = body.to_lowercase();
            // The upstream product name, spelled indirectly so the source stays free of it.
            let upstream = &["ki", "ro"].concat();
            for banned in [upstream, "mcwidget", "kas_"] {
                assert!(!lower.contains(banned), "{name} still mentions {banned}");
            }
        }
        for (skill, rel, body) in FILES {
            assert!(
                BUILTIN.iter().any(|(n, _)| n == skill),
                "{skill} file {rel} has no skill"
            );
            assert!(
                !body.to_lowercase().contains(&["ki", "ro"].concat()),
                "{rel}"
            );
        }
    }

    #[test]
    fn supporting_files_are_installed_and_rewritten_when_stale() {
        let d = tempfile::tempdir().unwrap();
        sync_into(d.path());
        let f = d.path().join("five-whys/scripts/five_whys.py");
        assert!(f.is_file());
        std::fs::write(&f, "tampered").unwrap();
        sync_into(d.path());
        assert!(std::fs::read_to_string(&f)
            .unwrap()
            .contains("five_whys.py"));
    }

    #[test]
    fn five_whys_script_runs_end_to_end() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        sync_into(d.path());
        let script = d.path().join("five-whys/scripts/five_whys.py");
        let log = d.path().join("log.jsonl");
        let run = |args: &[&str], stdin: &str| {
            use std::io::Write;
            let mut c = std::process::Command::new("python3")
                .arg("-I")
                .arg(&script)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
            let o = c.wait_with_output().unwrap();
            (
                o.status.success(),
                String::from_utf8_lossy(&o.stdout).to_string(),
            )
        };
        let l = log.to_str().unwrap();
        let (ok, out) = run(
            &[
                "ask",
                l,
                "--parent",
                "root",
                "--stage",
                "what",
                "--stdin-json",
            ],
            r#"{"q":"What is a $(whoami) cache?"}"#,
        );
        assert!(ok, "{out}");
        let (ok, _) = run(&["validate", l], "");
        assert!(ok);
        let (ok, out) = run(&["report", l, "--stdin-json"], r#"{"title":"T"}"#);
        assert!(ok);
        assert!(
            out.contains("$(whoami)"),
            "free text must round-trip verbatim: {out}"
        );
    }

    #[test]
    fn skills_reference_real_commands() {
        let cli = |t: &str| t.to_string();
        let all: String = BUILTIN
            .iter()
            .filter(|(n, _)| EXPECTED.contains(n))
            .map(|(_, b)| cli(b))
            .collect::<Vec<_>>()
            .join("\n");
        // every `dev-team <word>` the skills tell the model to run is a real top-level command
        let tops = [
            "browser",
            "improve",
            "radar",
            "fleet",
            "worktree",
            "monitor",
            "knowledge",
            "models",
            "memory",
            "sessions",
            "config",
            "ops",
            "setup",
            "run",
            "usage",
            "status",
        ];
        let re = regex::Regex::new(r"`dev-team ([a-z][a-z-]*)").unwrap();
        for c in re.captures_iter(&all) {
            let w = &c[1];
            assert!(
                tops.contains(&w),
                "skills mention unknown command `dev-team {w}`"
            );
        }
    }
}
