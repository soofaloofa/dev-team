//! Argv-aware reading of shell command lines.
//!
//! Text regexes over a whole command both over-block (`chmod +x a && ls /usr/lib` is not a chmod
//! of `/usr`) and under-block (`sudo rm -rf -- /`, `bash -c 'rm -rf /'`). This module splits a
//! command line into its simple commands (quotes, escapes, every separator, `$(..)` and backtick
//! bodies, heredoc bodies cut out), steps over command wrappers (`sudo`, `env`, `nohup`, ...), reads
//! nested payloads (`bash -c`, `eval`, `su -c`, `find -exec`, `xargs`) and returns each command as
//! a real argv. Built-in rules and user `argv:` patterns decide on `program` + `arguments`.
//!
//! The reader deliberately over-approximates what runs; it is not a shell. Anything it cannot
//! see (computed words, a script file, `awk system()`) is the OS sandbox's job.
use anyhow::{anyhow, Result};
use globset::{Glob, GlobMatcher};

const MAX_DEPTH: usize = 6;
const MAX_COMMANDS: usize = 512;

thread_local! {
    /// Set when a reader hit `MAX_DEPTH`/`MAX_COMMANDS` and stopped looking at the rest.
    static TRUNCATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn truncated() {
    TRUNCATED.with(|t| t.set(true));
}

/// True when `cmd` has more commands or deeper nesting than the reader examines, i.e. later
/// commands were never looked at. Callers must treat such a line as undecidable (fail closed),
/// otherwise padding a line with `true;` hides whatever follows.
pub fn too_complex(cmd: &str) -> bool {
    TRUNCATED.with(|t| t.set(false));
    let _ = commands(cmd);
    TRUNCATED.with(|t| t.replace(false))
}

fn is_assignment(w: &str) -> bool {
    let Some((name, _)) = w.split_once('=') else {
        return false;
    };
    let mut cs = name.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Split a command line into raw simple commands (each a list of unquoted words), including the
/// bodies of command substitutions. Wrappers are not yet stripped.
pub fn split_simple(cmd: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    split(cmd, 0, &mut out);
    out
}

/// Index one past the `)` that closes the `(` at `open` (which must hold `(`), or the end.
fn matching_paren(cs: &[char], open: usize) -> usize {
    let mut depth = 0i32;
    let mut i = open;
    let mut quote: Option<char> = None;
    while i < cs.len() {
        let c = cs[i];
        match quote {
            Some(q) => {
                if c == '\\' && q == '"' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\\' => i += 1,
                '\'' | '"' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            },
        }
        i += 1;
    }
    cs.len()
}

#[allow(unused_assignments)]
fn split(cmd: &str, depth: usize, out: &mut Vec<Vec<String>>) {
    if depth > MAX_DEPTH || out.len() > MAX_COMMANDS {
        truncated();
        return;
    }
    let cs: Vec<char> = cmd.chars().collect();
    let mut i = 0usize;
    let mut cur: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut skip_word = false; // next word is a redirection target
    let mut heredocs: Vec<(String, bool)> = Vec::new();

    macro_rules! flush {
        () => {
            if in_word {
                if skip_word {
                    skip_word = false;
                } else {
                    cur.push(std::mem::take(&mut word));
                }
                word.clear();
                in_word = false;
            }
        };
    }
    macro_rules! end_cmd {
        () => {
            flush!();
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        };
    }

    while i < cs.len() {
        let c = cs[i];
        match c {
            '\\' => {
                match cs.get(i + 1) {
                    Some('\n') => {}
                    Some(n) => {
                        word.push(*n);
                        in_word = true;
                    }
                    None => {}
                }
                i += 2;
                continue;
            }
            '\'' => {
                i += 1;
                while i < cs.len() && cs[i] != '\'' {
                    word.push(cs[i]);
                    i += 1;
                }
                in_word = true;
            }
            '"' => {
                i += 1;
                in_word = true;
                while i < cs.len() && cs[i] != '"' {
                    match cs[i] {
                        '\\' if i + 1 < cs.len() => {
                            let n = cs[i + 1];
                            if !matches!(n, '$' | '`' | '"' | '\\' | '\n') {
                                word.push('\\');
                            }
                            if n != '\n' {
                                word.push(n);
                            }
                            i += 1;
                        }
                        '$' if cs.get(i + 1) == Some(&'(') && cs.get(i + 2) != Some(&'(') => {
                            let end = matching_paren(&cs, i + 1);
                            let body: String =
                                cs[i + 2..end.saturating_sub(1).max(i + 2)].iter().collect();
                            split(&body, depth + 1, out);
                            word.push_str("$()");
                            i = end - 1;
                        }
                        '`' => {
                            let mut j = i + 1;
                            while j < cs.len() && cs[j] != '`' {
                                j += 1;
                            }
                            let body: String = cs[i + 1..j.min(cs.len())].iter().collect();
                            split(&body, depth + 1, out);
                            word.push_str("$()");
                            i = j;
                        }
                        ch => word.push(ch),
                    }
                    i += 1;
                }
            }
            '$' if cs.get(i + 1) == Some(&'(') => {
                in_word = true;
                if cs.get(i + 2) == Some(&'(') {
                    // arithmetic expansion: not a command
                    let end = matching_paren(&cs, i + 1);
                    word.push_str("$((..))");
                    i = end;
                    continue;
                }
                let end = matching_paren(&cs, i + 1);
                let body: String = cs[i + 2..end.saturating_sub(1).max(i + 2)].iter().collect();
                split(&body, depth + 1, out);
                word.push_str("$()");
                i = end;
                continue;
            }
            '`' => {
                let mut j = i + 1;
                while j < cs.len() && cs[j] != '`' {
                    if cs[j] == '\\' {
                        j += 1;
                    }
                    j += 1;
                }
                let body: String = cs[i + 1..j.min(cs.len())].iter().collect();
                split(&body, depth + 1, out);
                word.push_str("$()");
                in_word = true;
                i = j;
            }
            '\n' => {
                end_cmd!();
                // Cut heredoc bodies out so their text is not read as commands.
                if !heredocs.is_empty() {
                    let mut p = i + 1;
                    for (delim, strip) in std::mem::take(&mut heredocs) {
                        while p < cs.len() {
                            let mut e = p;
                            while e < cs.len() && cs[e] != '\n' {
                                e += 1;
                            }
                            let line: String = cs[p..e].iter().collect();
                            p = (e + 1).min(cs.len());
                            let l = if strip {
                                line.trim_start_matches('\t')
                            } else {
                                line.as_str()
                            };
                            if l == delim {
                                break;
                            }
                        }
                    }
                    i = p;
                    continue;
                }
            }
            ';' | '|' | '(' | ')' => {
                end_cmd!();
                if (c == '|' || c == ';') && cs.get(i + 1) == Some(&c) {
                    i += 1;
                }
                if c == '|' && cs.get(i + 1) == Some(&'&') {
                    i += 1;
                }
            }
            '&' => {
                if cs.get(i + 1) == Some(&'>') {
                    // `&>file` / `&>>file`
                    flush!();
                    i += 1;
                    while cs.get(i + 1) == Some(&'>') {
                        i += 1;
                    }
                    skip_word = true;
                } else {
                    end_cmd!();
                    if cs.get(i + 1) == Some(&'&') {
                        i += 1;
                    }
                }
            }
            '<' | '>' => {
                // An fd number glued to the operator (`2>`) is not a word.
                if in_word && !word.is_empty() && word.chars().all(|d| d.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                } else {
                    flush!();
                }
                let here = c == '<' && cs.get(i + 1) == Some(&'<') && cs.get(i + 2) != Some(&'<');
                if here {
                    i += 2;
                    let strip = cs.get(i) == Some(&'-');
                    if strip {
                        i += 1;
                    }
                    while i < cs.len() && (cs[i] == ' ' || cs[i] == '\t') {
                        i += 1;
                    }
                    let mut d = String::new();
                    while i < cs.len() && !cs[i].is_whitespace() && !";|&<>()".contains(cs[i]) {
                        if !matches!(cs[i], '\'' | '"' | '\\') {
                            d.push(cs[i]);
                        }
                        i += 1;
                    }
                    heredocs.push((d, strip));
                    continue;
                }
                // consume the rest of the operator
                while matches!(cs.get(i + 1), Some('<' | '>' | '&' | '|')) {
                    i += 1;
                }
                skip_word = true;
            }
            '#' if !in_word => {
                while i < cs.len() && cs[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            c if c.is_whitespace() => {
                flush!();
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
        i += 1;
    }
    end_cmd!();
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash", "fish"];
const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "!", "{", "}", "fi", "done", "time",
];

pub fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// Options that take a separate value, per wrapper; `pos` = positional words consumed before the
/// wrapped command.
fn wrapper(prog: &str) -> Option<(&'static [&'static str], usize)> {
    Some(match prog {
        "sudo" => (
            &["-u", "-g", "-h", "-p", "-C", "-T", "-r", "-t", "-U", "-D"],
            0,
        ),
        "doas" => (&["-u", "-C"], 0),
        "pkexec" => (&["--user"], 0),
        "runuser" => (&["-u", "-g", "-l"], 0),
        "env" => (&["-u", "-C", "-S"], 0),
        "command" | "builtin" | "exec" | "nohup" | "setsid" | "time" => (&[], 0),
        "nice" => (&["-n"], 0),
        "ionice" => (&["-c", "-n", "-p", "-t"], 0),
        "stdbuf" => (&["-i", "-o", "-e"], 0),
        "timeout" => (&["-s", "-k"], 1),
        "chroot" => (&["--userspec", "--groups"], 1),
        "nsenter" | "unshare" => (&[], 0),
        "flock" => (&["-w", "-E", "-c"], 1),
        "taskset" => (&[], 1),
        "chrt" => (&[], 1),
        "systemd-run" => (&["-p", "--property", "-u", "--unit", "--uid", "--gid"], 0),
        "xargs" => (
            &["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a", "-J", "-R"],
            0,
        ),
        _ => return None,
    })
}

/// Strip wrappers, assignments and shell keywords from the front of one simple command.
fn unwrap_cmd(mut a: &[String]) -> &[String] {
    for _ in 0..16 {
        while let Some(w) = a.first() {
            if is_assignment(w) || KEYWORDS.contains(&w.as_str()) {
                a = &a[1..];
            } else {
                break;
            }
        }
        let Some(first) = a.first() else {
            return a;
        };
        let Some((valued, mut pos)) = wrapper(basename(first)) else {
            return a;
        };
        let mut i = 1;
        while i < a.len() {
            let w = a[i].as_str();
            if w == "--" {
                i += 1;
                break;
            }
            if w.starts_with('-') && w.len() > 1 {
                // `-uroot` style glued values are one word; separate values consume the next word.
                if valued.contains(&w) {
                    i += 1;
                }
                i += 1;
            } else if is_assignment(w) && basename(first) == "env" {
                i += 1;
            } else {
                break;
            }
        }
        while pos > 0 && i < a.len() {
            i += 1;
            pos -= 1;
        }
        if i >= a.len() {
            return &a[a.len()..];
        }
        a = &a[i..];
    }
    a
}

/// Every command a line would run, as real argv (wrappers stripped, nested payloads included).
pub fn commands(cmd: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for raw in split_simple(cmd) {
        resolve(&raw, 0, &mut out);
    }
    out
}

fn resolve(raw: &[String], depth: usize, out: &mut Vec<Vec<String>>) {
    if depth > MAX_DEPTH || out.len() > MAX_COMMANDS {
        truncated();
        return;
    }
    let a = unwrap_cmd(raw);
    let Some(first) = a.first() else {
        return;
    };
    let prog = basename(first).to_ascii_lowercase();
    out.push(a.to_vec());
    let nested = |payload: &str, out: &mut Vec<Vec<String>>| {
        for r in split_simple(payload) {
            resolve(&r, depth + 1, out);
        }
    };
    if SHELLS.contains(&prog.as_str()) {
        // `bash -c PAYLOAD`, `bash -lc PAYLOAD`, `bash -c -- PAYLOAD`
        let mut i = 1;
        while i < a.len() {
            let w = a[i].as_str();
            if w.starts_with('-') && !w.starts_with("--") && w.contains('c') {
                if let Some(p) = a.get(i + 1) {
                    nested(p, out);
                }
                break;
            }
            if !w.starts_with('-') {
                break;
            }
            i += 1;
        }
    } else if prog == "eval" {
        nested(&a[1..].join(" "), out);
    } else if prog == "su" {
        if let Some(p) = a.iter().position(|w| w == "-c" || w == "--command") {
            if let Some(s) = a.get(p + 1) {
                nested(s, out);
            }
        }
    } else if prog == "find" || prog == "fd" {
        let mut i = 0;
        while i < a.len() {
            if matches!(
                a[i].as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir" | "-x" | "--exec"
            ) {
                let rest: Vec<String> = a[i + 1..]
                    .iter()
                    .take_while(|w| w.as_str() != ";" && w.as_str() != "+")
                    .cloned()
                    .collect();
                resolve(&rest, depth + 1, out);
            }
            i += 1;
        }
    }
}

// ------------------------------------------------------------------ built-in rules

const SYSTEM_DIRS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/etc",
    "/lib",
    "/lib64",
    "/boot",
    "/sys",
    "/proc",
    "/dev",
    "/System",
    "/Library",
    "/private/etc",
];
const RAW_DISKS: &[&str] = &[
    "/dev/sd",
    "/dev/hd",
    "/dev/vd",
    "/dev/xvd",
    "/dev/nvme",
    "/dev/mmcblk",
    "/dev/disk",
    "/dev/rdisk",
    "/dev/mapper",
];

fn norm_operand(w: &str) -> String {
    let mut s = w.trim().to_string();
    if s.starts_with("${HOME}") {
        s = s.replacen("${HOME}", "~", 1);
    } else if s.starts_with("$HOME") {
        s = s.replacen("$HOME", "~", 1);
    }
    // collapse `//` and trailing `/.` and `/`
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    while s.len() > 1 && (s.ends_with("/.") || s.ends_with('/')) {
        s.pop();
        if s.ends_with('/') && s.len() > 1 {
            continue;
        }
    }
    s
}

fn is_system_path(w: &str) -> bool {
    let p = norm_operand(w);
    if p == "/" || p == "/*" {
        return true;
    }
    SYSTEM_DIRS.iter().any(|d| {
        p == *d
            || p.strip_prefix(d)
                .map(|r| r.starts_with('/'))
                .unwrap_or(false)
    })
}

fn is_root_or_home(w: &str) -> bool {
    let p = norm_operand(w);
    matches!(
        p.as_str(),
        "/" | "/*" | "~" | "~/*" | "/home" | "/Users" | "/root"
    )
}

fn is_world_writable_mode(m: &str) -> bool {
    let m = m.trim();
    if !m.is_empty() && m.chars().all(|c| c.is_ascii_digit()) {
        let t = m.trim_start_matches('0');
        return t == "777";
    }
    // symbolic: `a+rwx`, `ugo=rwx`, `a=rwx`
    m.split(',').any(|clause| {
        let (who, rest) = match clause.find(['+', '=']) {
            Some(i) => (&clause[..i], &clause[i + 1..]),
            None => return false,
        };
        let everyone = who.is_empty()
            || who == "a"
            || (who.contains('u') && who.contains('g') && who.contains('o'));
        everyone && rest.contains('r') && rest.contains('w') && rest.contains('x')
    })
}

/// Deny reason for one argv under the built-in rules.
pub fn builtin_rule(a: &[String]) -> Option<String> {
    let prog = basename(a.first()?).to_ascii_lowercase();
    let args = &a[1..];
    let mut ops: Vec<&String> = Vec::new();
    let mut end_opts = false;
    for w in args {
        if !end_opts && w == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && w.starts_with('-') && w.len() > 1 {
            continue;
        }
        ops.push(w);
    }
    match prog.as_str() {
        "chmod" | "chown" | "chgrp" => {
            let has_ref = args.iter().any(|w| w.starts_with("--reference"));
            // chmod/chown/chgrp: first operand is the mode/owner unless --reference
            let files: Vec<&&String> = ops.iter().skip(if has_ref { 0 } else { 1 }).collect();
            if prog == "chmod" && !has_ref {
                // the mode is the first word that is not a known flag cluster (`-R`, `-v`, ...)
                let mode = args.iter().find(|w| {
                    !w.starts_with("--")
                        && !(w.starts_with('-') && w[1..].chars().all(|c| "RfvcHLPh".contains(c)))
                });
                if let Some(m) = mode {
                    if is_world_writable_mode(m) {
                        return Some(format!("chmod {m} makes files world-writable"));
                    }
                }
            }
            if let Some(f) = files.iter().find(|f| is_system_path(f)) {
                return Some(format!("{prog} on system path `{f}`"));
            }
            None
        }
        "dd" => {
            for w in args {
                if let Some(of) = w.strip_prefix("of=") {
                    if RAW_DISKS.iter().any(|d| of.starts_with(d)) {
                        return Some(format!("dd writing to raw device `{of}`"));
                    }
                }
            }
            None
        }
        "rm" | "rmdir" | "unlink" | "shred" | "srm" => {
            let recursive = args.iter().any(|w| {
                w == "--recursive"
                    || w == "-R"
                    || (w.starts_with('-') && !w.starts_with("--") && w.contains(['r', 'R']))
            });
            if prog == "rm" && !recursive {
                return None;
            }
            ops.iter()
                .find(|w| is_root_or_home(w) || is_system_path(w))
                .map(|w| format!("{prog} of protected location `{w}`"))
        }
        "mkfs" | "wipefs" | "fdisk" | "sfdisk" | "parted" | "diskutil" => {
            if prog.starts_with("mkfs")
                || ops
                    .iter()
                    .any(|w| RAW_DISKS.iter().any(|d| w.starts_with(d)))
            {
                Some(format!("{prog} on a raw device"))
            } else {
                None
            }
        }
        p if p.starts_with("mkfs.") => Some("mkfs on a raw device".into()),
        _ => crate::deny_rules::rule(&prog, args),
    }
}

/// First built-in argv rule hit anywhere in the command line (including nested payloads).
pub fn builtin_deny(cmd: &str) -> Option<String> {
    commands(cmd).iter().find_map(|a| builtin_rule(a))
}

// ------------------------------------------------------------------ user patterns

/// `argv:<program-glob> <arg-glob>...`. The program matches the basename of argv[0]; every arg
/// glob must match at least one argument (any position); an arg glob starting with `!` must match
/// none. Evaluated against every command the line runs, nested ones included.
#[derive(Debug, Clone)]
pub struct ArgvPattern {
    prog: GlobMatcher,
    must: Vec<GlobMatcher>,
    must_not: Vec<GlobMatcher>,
}

impl ArgvPattern {
    /// `spec` without the `argv:` prefix.
    pub fn new(spec: &str) -> Result<Self> {
        let words: Vec<String> = split_simple(spec).into_iter().flatten().collect();
        let (prog, rest) = words
            .split_first()
            .ok_or_else(|| anyhow!("empty argv pattern"))?;
        let g = |s: &str| -> Result<GlobMatcher> { Ok(Glob::new(s)?.compile_matcher()) };
        let mut must = Vec::new();
        let mut must_not = Vec::new();
        for w in rest {
            match w.strip_prefix('!') {
                Some(n) if !n.is_empty() => must_not.push(g(n)?),
                _ => must.push(g(w)?),
            }
        }
        Ok(Self {
            prog: g(prog)?,
            must,
            must_not,
        })
    }

    pub fn matches_argv(&self, a: &[String]) -> bool {
        let Some(first) = a.first() else {
            return false;
        };
        if !self.prog.is_match(basename(first)) {
            return false;
        }
        let args = &a[1..];
        self.must.iter().all(|m| args.iter().any(|w| m.is_match(w)))
            && !self
                .must_not
                .iter()
                .any(|m| args.iter().any(|w| m.is_match(w)))
    }

    pub fn is_match(&self, cmd: &str) -> bool {
        commands(cmd).iter().any(|a| self.matches_argv(a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_lines_are_flagged_as_too_complex() {
        let padded = format!("{}rm -rf \"/\"", "true;".repeat(600));
        assert!(too_complex(&padded));
        assert!(!too_complex("ls && echo hi"));
    }

    fn progs(cmd: &str) -> Vec<String> {
        commands(cmd).iter().map(|a| a.join(" ")).collect()
    }

    #[test]
    fn splits_separators_quotes_and_wrappers() {
        assert_eq!(
            progs("ls -la && echo 'a;b' | wc"),
            ["ls -la", "echo a;b", "wc"]
        );
        assert_eq!(progs("sudo -u root env FOO=1 nohup rm -rf x"), ["rm -rf x"]);
        assert_eq!(progs("timeout 5 git status"), ["git status"]);
        assert_eq!(progs("A=1 B=2 make"), ["make"]);
        assert_eq!(
            progs("echo hi > out.txt 2>&1; cat out.txt"),
            ["echo hi", "cat out.txt"]
        );
    }

    #[test]
    fn reads_nested_payloads() {
        let c = progs("bash -c 'echo a; rm -rf /'");
        assert!(c.contains(&"rm -rf /".to_string()), "{c:?}");
        let c = progs("echo $(chmod 777 f)");
        assert!(c.contains(&"chmod 777 f".to_string()), "{c:?}");
        let c = progs("echo `id`");
        assert!(c.contains(&"id".to_string()));
        let c = progs("find . -name x -exec rm -rf / \\;");
        assert!(c.contains(&"rm -rf /".to_string()), "{c:?}");
        let c = progs("sh -lc \"git push --force\"");
        assert!(c.contains(&"git push --force".to_string()));
        let c = progs("echo x | xargs -n1 rm -rf /");
        assert!(c.contains(&"rm -rf /".to_string()), "{c:?}");
    }

    #[test]
    fn heredoc_bodies_are_not_commands() {
        let c = progs("cat <<EOF\nrm -rf /\nEOF\nls");
        assert_eq!(c, ["cat", "ls"]);
        let c = progs("cat <<'EOF' > f\nchmod 777 /etc\nEOF");
        assert_eq!(c, ["cat"]);
    }

    #[test]
    fn builtin_rules_use_real_argv() {
        assert!(builtin_deny("chmod 777 f").is_some());
        assert!(builtin_deny("chmod -R 0777 dir").is_some());
        assert!(builtin_deny("chmod a+rwx f").is_some());
        assert!(builtin_deny("chmod +x a && ls /usr/lib").is_none());
        assert!(builtin_deny("chmod 755 /etc/passwd").is_some());
        assert!(builtin_deny("chown root /usr/bin/x").is_some());
        assert!(builtin_deny("chown me:me ./build").is_none());
        assert!(builtin_deny("dd if=/dev/zero of=/dev/sda").is_some());
        assert!(builtin_deny("dd if=x of=disk.img").is_none());
        assert!(builtin_deny("echo dd of=/dev/sda").is_none());
        assert!(builtin_deny("sudo rm -rf -- /").is_some());
        assert!(builtin_deny("rm --recursive --force /etc").is_some());
        assert!(builtin_deny("bash -c 'rm -rf ~'").is_some());
        assert!(builtin_deny("rm -rf ./target").is_none());
        assert!(builtin_deny("rm file.txt").is_none());
        assert!(builtin_deny("git commit -m 'rm -rf /'").is_none());
        assert!(builtin_deny("mkfs.ext4 /dev/sda1").is_some());
    }

    #[test]
    fn user_argv_patterns() {
        let p = ArgvPattern::new("git push --force*").unwrap();
        assert!(p.is_match("git push --force origin main"));
        assert!(p.is_match("cd x && /usr/bin/git push origin --force-with-lease"));
        assert!(p.is_match("sudo git -C repo push --force"));
        assert!(!p.is_match("git push origin main"));
        assert!(!p.is_match("echo git push --force"));
        let q = ArgvPattern::new("npm publish !--dry-run").unwrap();
        assert!(q.is_match("npm publish"));
        assert!(!q.is_match("npm publish --dry-run"));
        assert!(ArgvPattern::new("").is_err());
    }
}
