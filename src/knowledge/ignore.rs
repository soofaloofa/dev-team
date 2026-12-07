//! `.dtignore` (and `.kiroignore`) rules for knowledge folder scans: a documented SUBSET of
//! gitignore. Supported: `#` comments, blank lines, trailing `/` (dirs only), leading `/`
//! (root-anchored), embedded `/` (anchored), `*` `?` `**` (segment-aligned only) and `!` negation
//! where the last matching rule wins. Not supported: `[a-z]` classes, escapes other than a leading
//! `\#`/`\!`, nested rule files, re-including under an excluded directory. `.gitignore` is
//! deliberately NOT read: a file that stops being discovered is treated as deleted by a scan.
use regex::Regex;
use std::path::Path;

/// Rule file names, in priority order (the first present is used).
pub const FILENAMES: &[&str] = &[".dtignore", ".kiroignore"];
pub const MAX_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_RULES: usize = 1000;

#[derive(Debug, Clone)]
struct Rule {
    regex: Regex,
    dir_only: bool,
    negated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct IgnoreRules {
    rules: Vec<Rule>,
}

fn translate(p: &[char]) -> String {
    let mut out = String::new();
    let n = p.len();
    let mut i = 0;
    let starts = |i: usize, s: &str| {
        let cs: Vec<char> = s.chars().collect();
        p.len() >= i + cs.len() && p[i..i + cs.len()] == cs[..]
    };
    while i < n {
        if starts(i, "**/") && (i == 0 || p[i - 1] == '/') {
            out.push_str("(?:[^/]+/)*");
            i += 3;
        } else if starts(i, "**") && (i == 0 || p[i - 1] == '/') && i + 2 == n {
            out.push_str(".*");
            i += 2;
        } else if p[i] == '*' {
            out.push_str("[^/]*");
            i += 1;
        } else if p[i] == '?' {
            out.push_str("[^/]");
            i += 1;
        } else {
            out.push_str(&regex::escape(&p[i].to_string()));
            i += 1;
        }
    }
    out
}

fn compile(line: &str) -> Option<Rule> {
    let mut line = line.trim_end().to_string();
    if line.is_empty() || line.trim_start().starts_with('#') {
        return None;
    }
    let mut negated = false;
    if let Some(r) = line.strip_prefix('!') {
        negated = true;
        line = r.to_string();
    } else if line.starts_with("\\#") || line.starts_with("\\!") {
        line = line[1..].to_string();
    }
    if line.is_empty() {
        return None;
    }
    let dir_only = line.ends_with('/');
    let body = if dir_only {
        &line[..line.len() - 1]
    } else {
        &line[..]
    };
    let anchored = body.contains('/');
    let body = body.trim_start_matches('/');
    if body.is_empty() {
        return None;
    }
    let prefix = if anchored { "" } else { "(?:[^/]+/)*" };
    let chars: Vec<char> = body.chars().collect();
    let regex = Regex::new(&format!("^{prefix}{}$", translate(&chars))).ok()?;
    Some(Rule {
        regex,
        dir_only,
        negated,
    })
}

impl IgnoreRules {
    pub fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for l in text.lines() {
            if let Some(r) = compile(l) {
                rules.push(r);
            }
            if rules.len() >= MAX_RULES {
                break;
            }
        }
        Self { rules }
    }

    /// Decode raw bytes: UTF-16 with a BOM, else UTF-8 (BOM stripped, lossy).
    pub fn decode(raw: &[u8]) -> String {
        let u16s = |b: &[u8], le: bool| -> String {
            let v: Vec<u16> = b
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| {
                    if le {
                        u16::from_le_bytes([c[0], c[1]])
                    } else {
                        u16::from_be_bytes([c[0], c[1]])
                    }
                })
                .collect();
            String::from_utf16_lossy(&v)
        };
        if raw.starts_with(&[0xFF, 0xFE]) {
            u16s(&raw[2..], true)
        } else if raw.starts_with(&[0xFE, 0xFF]) {
            u16s(&raw[2..], false)
        } else {
            let b = raw.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(raw);
            String::from_utf8_lossy(b).to_string()
        }
    }

    /// Load `<root>/.dtignore` or `<root>/.kiroignore`. Never fails: unreadable/oversized
    /// files mean "no extra exclusions".
    pub fn load(root: &Path) -> Self {
        for n in FILENAMES {
            let p = root.join(n);
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if !md.is_file() || md.len() > MAX_FILE_BYTES {
                return Self::default();
            }
            return match std::fs::read(&p) {
                Ok(b) => Self::parse(&Self::decode(&b)),
                Err(_) => Self::default(),
            };
        }
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// True when `rel` (`/`-separated, root-relative) is excluded; ancestors are tested too.
    pub fn is_ignored(&self, rel: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let parts: Vec<&str> = rel
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect();
        for depth in 1..=parts.len() {
            let cand = parts[..depth].join("/");
            if self.matches(&cand, is_dir || depth < parts.len()) {
                return true;
            }
        }
        false
    }

    fn matches(&self, path: &str, is_dir: bool) -> bool {
        let mut res = false;
        for r in &self.rules {
            if r.dir_only && !is_dir {
                continue;
            }
            if r.regex.is_match(path) {
                res = !r.negated;
            }
        }
        res
    }
}

/// Is `name` one of the rule-file names (never indexed)?
pub fn is_rule_file(name: &str) -> bool {
    FILENAMES.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ig(s: &str) -> IgnoreRules {
        IgnoreRules::parse(s)
    }

    #[test]
    fn basename_anchored_dir_and_comments() {
        let r = ig("# c\n\n*.log\n/build\ndocs/gen\ncdk.out/\n");
        assert!(r.is_ignored("a/b/x.log", false));
        assert!(r.is_ignored("build", true));
        assert!(!r.is_ignored("sub/build", true));
        assert!(r.is_ignored("docs/gen", false));
        assert!(!r.is_ignored("x/docs/gen", false));
        assert!(r.is_ignored("cdk.out", true));
        assert!(!r.is_ignored("cdk.out", false)); // dir-only rule, a file with that name stays
        assert!(r.is_ignored("p/cdk.out/a.md", false)); // ancestor dir excluded
    }

    #[test]
    fn negation_last_wins_and_doublestar() {
        let r = ig("*.md\n!keep.md\n");
        assert!(r.is_ignored("a.md", false));
        assert!(!r.is_ignored("keep.md", false));
        assert!(!r.is_ignored("d/keep.md", false));
        let r = ig("logs/**\n**/tmp/x.txt\na**b\n");
        assert!(r.is_ignored("logs/a/b.txt", false));
        assert!(r.is_ignored("q/r/tmp/x.txt", false));
        assert!(r.is_ignored("tmp/x.txt", false));
        assert!(r.is_ignored("axxb", false));
        assert!(!r.is_ignored("a/b", false)); // a**b stays within one segment
    }

    #[test]
    fn escapes_brackets_literal_and_not_under_excluded_dir() {
        let r = ig("\\#hash\n[ab].md\nout/\n!out/keep.md\n");
        assert!(r.is_ignored("#hash", false));
        assert!(r.is_ignored("[ab].md", false));
        assert!(!r.is_ignored("a.md", false));
        assert!(r.is_ignored("out/keep.md", false));
    }

    #[test]
    fn caps_and_decoding() {
        let many: String = (0..1500).map(|i| format!("f{i}\n")).collect();
        assert_eq!(ig(&many).rules.len(), MAX_RULES);
        let mut b = vec![0xFF, 0xFE];
        for u in "*.tmp\r\nsecret/\r\n".encode_utf16() {
            b.extend(u.to_le_bytes());
        }
        let r = ig(&IgnoreRules::decode(&b));
        assert!(r.is_ignored("x.tmp", false) && r.is_ignored("secret", true));
        let r = ig(&IgnoreRules::decode(b"\xEF\xBB\xBF*.bak\n"));
        assert!(r.is_ignored("a.bak", false));
    }

    #[test]
    fn load_prefers_dtignore_and_skips_oversized() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".kiroignore"), "a.md\n").unwrap();
        assert!(IgnoreRules::load(d.path()).is_ignored("a.md", false));
        std::fs::write(d.path().join(".dtignore"), "b.md\n").unwrap();
        let r = IgnoreRules::load(d.path());
        assert!(r.is_ignored("b.md", false) && !r.is_ignored("a.md", false));
        std::fs::write(d.path().join(".dtignore"), "x\n".repeat(40_000)).unwrap();
        assert!(IgnoreRules::load(d.path()).is_empty());
    }
}
