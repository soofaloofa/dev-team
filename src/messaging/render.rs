//! Outbound presentation: fence-safe message splitting and per-target table rendering.
//!
//! * [`split_markdown_safe`] cuts a reply into transport-sized chunks without breaking fenced code:
//!   a cut inside a fence seals the chunk with a synthetic closer and reopens the next chunk with
//!   the original opener line (language tag kept). The fence grammar follows CommonMark: an opener
//!   is up to three spaces of indent and a run of 3+ backticks or tildes; a closer is a run of the
//!   same character at least as long with nothing else on the line; fence content is opaque.
//! * [`render_tables`] converts GFM pipe tables into something a chat channel can show (cards or a
//!   monospace grid). It is an outbound transform only: the canonical text is never rewritten.
use std::collections::VecDeque;

fn clen(s: &str) -> usize {
    s.chars().count()
}

#[derive(Clone, Debug, PartialEq)]
struct Fence {
    ch: char,
    len: usize,
    opener: String,
}

fn indent_of(t: &str) -> Option<usize> {
    let n = t.chars().take_while(|c| *c == ' ').count();
    (n <= 3).then_some(n)
}

fn fence_open(line: &str) -> Option<Fence> {
    let t = line.trim_end_matches(['\n', '\r']);
    let ind = indent_of(t)?;
    let rest = &t[ind..];
    let ch = rest.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let n = rest.chars().take_while(|c| *c == ch).count();
    if n < 3 {
        return None;
    }
    if ch == '`' && rest[n..].contains('`') {
        return None;
    }
    Some(Fence {
        ch,
        len: n,
        opener: t.to_string(),
    })
}

fn fence_closes(line: &str, f: &Fence) -> bool {
    let t = line.trim_end_matches(['\n', '\r']);
    let Some(ind) = indent_of(t) else {
        return false;
    };
    let rest = &t[ind..];
    let run = rest.chars().take_while(|c| *c == f.ch).count();
    run >= f.len && rest[run..].trim().is_empty()
}

/// Fence state after `line`.
fn advance(state: &Option<Fence>, line: &str) -> Option<Fence> {
    match state {
        Some(f) => (!fence_closes(line, f)).then(|| f.clone()),
        None => fence_open(line),
    }
}

fn closer_of(f: &Fence) -> String {
    f.ch.to_string().repeat(f.len)
}

/// Split `text` into chunks of at most `limit - reserve` characters. Empty text gives no chunks;
/// text that fits (or a non-positive budget) gives one. See the module docs for the fence rules.
pub fn split_markdown_safe(text: &str, limit: usize, reserve: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![];
    }
    let budget = limit.saturating_sub(reserve);
    if limit == 0 || budget == 0 || clen(text) <= budget {
        return vec![text.to_string()];
    }
    let mut out: Vec<String> = vec![];
    let mut cur = String::new();
    let mut cur_chars = 0usize;
    let mut fence: Option<Fence> = None;
    // Byte/char offset in `cur` of the last paragraph break taken outside any fence.
    let mut para_cut: Option<(usize, usize)> = None;
    // `cur` holds nothing but a reopened fence header.
    let mut fresh = true;
    let mut pending: VecDeque<String> = text.split_inclusive('\n').map(String::from).collect();

    let seal = |cur: &mut String, fence: &Option<Fence>, out: &mut Vec<String>| {
        let mut c = std::mem::take(cur);
        match fence {
            Some(f) => {
                if !c.ends_with('\n') {
                    c.push('\n');
                }
                c.push_str(&closer_of(f));
            }
            None => c.truncate(c.trim_end().len()),
        }
        if !c.is_empty() {
            out.push(c);
        }
    };

    while let Some(line) = pending.pop_front() {
        let after = advance(&fence, &line);
        let closer_cost = after.as_ref().map(|f| f.len + 1).unwrap_or(0);
        let lc = clen(&line);
        if cur_chars + lc + closer_cost <= budget {
            cur.push_str(&line);
            cur_chars += lc;
            fence = after;
            fresh = false;
            if fence.is_none() && line.trim().is_empty() {
                para_cut = Some((cur.len(), cur_chars));
            }
            continue;
        }
        if !fresh {
            match &fence {
                None => {
                    if let Some((b, _)) = para_cut.filter(|(_, c)| c * 2 >= budget) {
                        let tail = cur.split_off(b);
                        seal(&mut cur, &None, &mut out);
                        pending.push_front(line);
                        for l in tail.split_inclusive('\n').rev() {
                            pending.push_front(l.to_string());
                        }
                    } else {
                        seal(&mut cur, &None, &mut out);
                        pending.push_front(line);
                    }
                    cur_chars = 0;
                    para_cut = None;
                    fresh = true;
                }
                Some(f) => {
                    let f = f.clone();
                    seal(&mut cur, &Some(f.clone()), &mut out);
                    cur = format!("{}\n", f.opener);
                    cur_chars = clen(&cur);
                    para_cut = None;
                    fresh = true;
                    pending.push_front(line);
                }
            }
            continue;
        }
        // The line cannot fit even in a fresh chunk: cut it, preferring a space.
        let reserve_close = fence.as_ref().map(|f| f.len + 1).unwrap_or(0);
        let avail = budget.saturating_sub(cur_chars + reserve_close).max(1);
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let mut cut = avail.min(chars.len());
        if cut < chars.len() {
            if let Some(sp) = chars[..cut].iter().rposition(|(_, c)| *c == ' ') {
                if sp + 1 > cut / 2 {
                    cut = sp + 1;
                }
            }
        }
        let byte = chars.get(cut).map(|(b, _)| *b).unwrap_or(line.len());
        let (head, rest) = line.split_at(byte);
        cur.push_str(head);
        let f = fence.clone();
        seal(&mut cur, &f, &mut out);
        cur_chars = 0;
        para_cut = None;
        if let Some(f) = &fence {
            cur = format!("{}\n", f.opener);
            cur_chars = clen(&cur);
        }
        fresh = true;
        if !rest.is_empty() {
            pending.push_front(rest.to_string());
        }
    }
    if !fresh && !cur.is_empty() {
        // The final chunk keeps an unclosed fence open on purpose.
        if fence.is_none() {
            cur.truncate(cur.trim_end().len());
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// tables

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableMode {
    /// No conversion.
    Off,
    /// One card per row.
    Cards,
    /// Aligned monospace grid in a code fence.
    Grid,
    /// The target renders tables itself.
    Native,
    /// A grid while it fits `GRID_MAX_DISPLAY_COLUMNS`, cards once it does not.
    #[default]
    Auto,
}

pub const GRID_MAX_DISPLAY_COLUMNS: usize = 42;

impl TableMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Self::Off,
            "cards" => Self::Cards,
            "grid" => Self::Grid,
            "native" => Self::Native,
            _ => Self::Auto,
        }
    }
    /// Resolve against the target's capability: `native` on a target that cannot render tables
    /// becomes cards (never raw pipes); `auto` on a native target is off.
    pub fn resolve(self, native_tables: bool) -> Self {
        match (self, native_tables) {
            (Self::Native, true) => Self::Off,
            (Self::Native, false) => Self::Cards,
            (Self::Auto, true) => Self::Off,
            (m, _) => m,
        }
    }
}

/// Terminal columns a string occupies: wide East Asian characters count two, combining marks and
/// zero-width characters none.
pub fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let u = c as u32;
            if (0x0300..=0x036F).contains(&u)
                || (0x200B..=0x200F).contains(&u)
                || u == 0xFE0F
                || u == 0x2060
                || u == 0xFEFF
            {
                0
            } else if (0x1100..=0x115F).contains(&u)
                || (0x2E80..=0xA4CF).contains(&u)
                || (0xAC00..=0xD7A3).contains(&u)
                || (0xF900..=0xFAFF).contains(&u)
                || (0xFE30..=0xFE6F).contains(&u)
                || (0xFF00..=0xFF60).contains(&u)
                || (0xFFE0..=0xFFE6).contains(&u)
                || (0x1F300..=0x1F64F).contains(&u)
                || (0x1F900..=0x1F9FF).contains(&u)
                || (0x20000..=0x3FFFD).contains(&u)
            {
                2
            } else {
                1
            }
        })
        .sum()
}

/// Split a table row into cells. A pipe is content when escaped (`\|`) or inside an inline code
/// span; outer pipes are dropped.
fn split_cells(row: &str) -> Vec<String> {
    let t = row.trim();
    let mut cells = vec![];
    let mut cur = String::new();
    let mut in_code = false;
    let mut it = t.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' if it.peek() == Some(&'|') => {
                cur.push('|');
                it.next();
            }
            '`' => {
                in_code = !in_code;
                cur.push(c);
            }
            '|' if !in_code => {
                cells.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    cells.push(cur);
    if t.starts_with('|') && !cells.is_empty() {
        cells.remove(0);
    }
    if t.ends_with('|') && !t.ends_with("\\|") && !cells.is_empty() {
        cells.pop();
    }
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

fn is_separator(row: &str, ncols: usize) -> bool {
    let cells = split_cells(row);
    if cells.len() != ncols || !row.contains('-') {
        return false;
    }
    cells.iter().all(|c| {
        let c = c.trim_matches(':');
        !c.is_empty() && c.chars().all(|x| x == '-')
    })
}

fn looks_like_row(line: &str) -> bool {
    let t = line.trim();
    t.contains('|') && !t.starts_with("[OPTIONS:") && !t.starts_with("[STEERING")
}

fn block_starter(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("- ") && !t.contains('|')
        || t.starts_with("> ")
        || t.starts_with("# ")
        || t.starts_with('<')
}

fn render_cards(headers: &[String], rows: &[Vec<String>]) -> Option<String> {
    let mut blocks = vec![];
    for r in rows {
        let mut lines = vec![];
        let first = r.first().map(|s| s.as_str()).unwrap_or("");
        if !first.is_empty() {
            lines.push(format!("**{first}**"));
        }
        for (j, h) in headers.iter().enumerate().skip(1) {
            let v = r.get(j).map(|s| s.as_str()).unwrap_or("");
            if !v.is_empty() {
                lines.push(format!("{h}: {v}"));
            }
        }
        if !lines.is_empty() {
            blocks.push(lines.join("\n"));
        }
    }
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

fn grid_lines(headers: &[String], rows: &[Vec<String>]) -> Vec<String> {
    let n = headers.len();
    let mut w = vec![0usize; n];
    for (j, h) in headers.iter().enumerate() {
        w[j] = display_width(h);
    }
    for r in rows {
        for (j, c) in r.iter().enumerate().take(n) {
            w[j] = w[j].max(display_width(c));
        }
    }
    let fmt = |cells: &[String]| {
        let mut parts = vec![];
        for (j, width) in w.iter().enumerate() {
            let c = cells.get(j).map(|s| s.as_str()).unwrap_or("");
            parts.push(format!("{c}{}", " ".repeat(width - display_width(c))));
        }
        parts.join("  ").trim_end().to_string()
    };
    let mut lines = vec![fmt(headers)];
    lines.push(
        w.iter()
            .map(|x| "-".repeat((*x).max(1)))
            .collect::<Vec<_>>()
            .join("  "),
    );
    for r in rows {
        lines.push(fmt(r));
    }
    lines
}

fn render_grid(headers: &[String], rows: &[Vec<String>]) -> String {
    let body = grid_lines(headers, rows);
    let longest_tick_run = body
        .iter()
        .flat_map(|l| l.split(|c| c != '`').map(|r| r.len()).collect::<Vec<_>>())
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest_tick_run + 1).max(3));
    format!("{fence}\n{}\n{fence}", body.join("\n"))
}

/// Convert GFM tables in `text` according to `mode` (already resolved against the target).
/// Anything that is not unambiguously a table, and anything inside a code fence, is left alone.
pub fn render_tables(text: &str, mode: TableMode) -> String {
    if matches!(mode, TableMode::Off | TableMode::Native) || !text.contains('|') {
        return text.to_string();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<Fence> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if fence.is_some() {
            fence = advance(&fence, line);
            out.push_str(line);
            i += 1;
            continue;
        }
        if fence_open(line).is_some() {
            fence = advance(&fence, line);
            out.push_str(line);
            i += 1;
            continue;
        }
        let bare = line.trim_end_matches(['\n', '\r']);
        let indent = bare.chars().take_while(|c| *c == ' ').count();
        let is_header =
            looks_like_row(bare) && indent <= 3 && !block_starter(bare) && i + 1 < lines.len();
        if is_header {
            let headers = split_cells(bare);
            let sep = lines[i + 1].trim_end_matches(['\n', '\r']);
            if headers.len() >= 2 && is_separator(sep, headers.len()) {
                let mut rows = vec![];
                let mut j = i + 2;
                while j < lines.len() {
                    let r = lines[j].trim_end_matches(['\n', '\r']);
                    if r.trim().is_empty() || !looks_like_row(r) || fence_open(r).is_some() {
                        break;
                    }
                    rows.push(split_cells(r));
                    j += 1;
                }
                let trailing_nl = lines[j - 1].ends_with('\n');
                let eff = match mode {
                    TableMode::Auto => {
                        let g = grid_lines(&headers, &rows);
                        if g.iter().map(|l| display_width(l)).max().unwrap_or(0)
                            <= GRID_MAX_DISPLAY_COLUMNS
                        {
                            TableMode::Grid
                        } else {
                            TableMode::Cards
                        }
                    }
                    m => m,
                };
                let rendered = match eff {
                    TableMode::Cards if !rows.is_empty() => render_cards(&headers, &rows),
                    _ => None,
                }
                .unwrap_or_else(|| render_grid(&headers, &rows));
                let pad = " ".repeat(indent);
                let rendered = rendered
                    .lines()
                    .map(|l| {
                        if l.is_empty() {
                            String::new()
                        } else {
                            format!("{pad}{l}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push_str(&rendered);
                if trailing_nl {
                    out.push('\n');
                }
                i = j;
                continue;
            }
        }
        out.push_str(line);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn balanced(chunk: &str) -> bool {
        let mut f: Option<Fence> = None;
        for l in chunk.split_inclusive('\n') {
            f = advance(&f, l);
        }
        f.is_none()
    }

    #[test]
    fn short_and_empty() {
        assert!(split_markdown_safe("", 10, 0).is_empty());
        assert_eq!(split_markdown_safe("abc", 10, 0), vec!["abc"]);
        assert_eq!(split_markdown_safe("abc", 0, 0), vec!["abc"]);
        assert_eq!(split_markdown_safe("abcdef", 4, 4), vec!["abcdef"]);
    }

    #[test]
    fn every_chunk_within_budget_and_fences_balanced() {
        let body = (0..40)
            .map(|i| format!("let x{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("intro text\n\n```rust\n{body}\n```\n\noutro text here");
        let c = split_markdown_safe(&text, 90, 0);
        assert!(c.len() > 3);
        for (i, ch) in c.iter().enumerate() {
            assert!(clen(ch) <= 90, "chunk {i} too long: {}", clen(ch));
            assert!(balanced(ch), "unbalanced chunk {i}: {ch:?}");
        }
        // The language tag is carried into every continuation chunk.
        assert!(c[1].starts_with("```rust\n"), "{:?}", c[1]);
        // No content is lost: strip synthetic fence lines and compare.
        let joined: String = c.concat();
        for i in 0..40 {
            assert!(joined.contains(&format!("let x{i} = {i};")));
        }
        assert!(c.last().unwrap().ends_with("outro text here"));
    }

    #[test]
    fn backticks_inside_a_longer_fence_are_content() {
        let text = format!(
            "````diff\n{}\n```\nmore\n````\ntail",
            "+ line\n".repeat(30).trim_end()
        );
        let c = split_markdown_safe(&text, 60, 0);
        for ch in &c[..c.len() - 1] {
            assert!(ch.starts_with("````diff") || !ch.contains("```"), "{ch:?}");
            assert!(balanced(ch), "{ch:?}");
        }
    }

    #[test]
    fn tilde_fences_and_unclosed_final() {
        let text = format!("~~~sh\n{}", "echo hi\n".repeat(30));
        let c = split_markdown_safe(&text, 50, 0);
        assert!(c.len() > 2);
        for ch in &c[..c.len() - 1] {
            assert!(ch.ends_with("~~~"), "{ch:?}");
        }
        // The last chunk of an unclosed fence stays open.
        assert!(!balanced(c.last().unwrap()));
    }

    #[test]
    fn long_line_and_pathological_input_terminate() {
        let c = split_markdown_safe(&"z".repeat(10_000), 100, 0);
        assert_eq!(c.concat().len(), 10_000);
        assert!(c.iter().all(|s| clen(s) <= 100));
        let c = split_markdown_safe(&"`".repeat(5000), 50, 0);
        assert!(!c.is_empty());
        let c = split_markdown_safe("```a\nb\n```", 3, 0);
        assert!(!c.is_empty());
    }

    #[test]
    fn prefers_paragraph_breaks() {
        let text = format!("{}\n\n{}", "a".repeat(60), "b".repeat(60));
        let c = split_markdown_safe(&text, 100, 0);
        assert_eq!(c, vec!["a".repeat(60), "b".repeat(60)]);
    }

    #[test]
    fn unicode_is_char_counted() {
        let c = split_markdown_safe(&"é".repeat(100), 30, 0);
        assert!(c.iter().all(|s| clen(s) <= 30));
        assert_eq!(c.concat().chars().count(), 100);
    }

    const TABLE: &str = "| name | qty |\n|------|----:|\n| apple | 3 |\n| pear | 10 |\n";

    #[test]
    fn table_modes() {
        assert_eq!(render_tables(TABLE, TableMode::Off), TABLE);
        let cards = render_tables(TABLE, TableMode::Cards);
        assert_eq!(cards, "**apple**\nqty: 3\n\n**pear**\nqty: 10\n");
        let grid = render_tables(TABLE, TableMode::Grid);
        assert!(grid.starts_with("```\nname   qty\n"), "{grid}");
        assert!(grid.contains("apple  3"));
        assert!(!grid.contains('|'));
        // Auto: narrow -> grid, wide -> cards.
        assert!(render_tables(TABLE, TableMode::Auto).starts_with("```"));
        let wide = format!("| a | b |\n|---|---|\n| {} | y |\n", "x".repeat(60));
        assert!(render_tables(&wide, TableMode::Auto).starts_with("**"));
        // Idempotent.
        let once = render_tables(TABLE, TableMode::Auto);
        assert_eq!(render_tables(&once, TableMode::Auto), once);
    }

    #[test]
    fn tables_conservative() {
        // Prose with pipes, code fences and malformed tables are untouched.
        let prose = "use a | b to pipe\nnext line\n";
        assert_eq!(render_tables(prose, TableMode::Grid), prose);
        let fenced = format!("```\n{TABLE}```\n");
        assert_eq!(render_tables(&fenced, TableMode::Grid), fenced);
        let bad = "| a | b |\n|---|\n| 1 | 2 |\n";
        assert_eq!(render_tables(bad, TableMode::Grid), bad);
        // Surrounding text is preserved exactly.
        let mixed = format!("before\n\n{TABLE}\nafter");
        let r = render_tables(&mixed, TableMode::Cards);
        assert!(r.starts_with("before\n\n**apple**"));
        assert!(r.ends_with("\nafter"));
    }

    #[test]
    fn table_cells_escapes_and_widths() {
        let t = "| k | v |\n|---|---|\n| `a|b` | x\\|y |\n";
        let c = render_tables(t, TableMode::Cards);
        assert!(c.contains("**`a|b`**") && c.contains("v: x|y"), "{c}");
        assert_eq!(display_width("日本"), 4);
        assert_eq!(display_width("e\u{0301}"), 1);
        let cjk = "| 名 | v |\n|---|---|\n| 日本語 | 1 |\n";
        let g = render_tables(cjk, TableMode::Grid);
        assert!(g.contains("日本語  1"), "{g}");
    }

    #[test]
    fn cards_keep_blank_cells_and_degenerate_cases() {
        let t = "| k | a | b |\n|---|---|---|\n| one |  | z |\n| | y | |\n";
        let c = render_tables(t, TableMode::Cards);
        assert!(c.contains("**one**\nb: z"), "{c}");
        assert!(c.contains("\n\ny: ") || c.contains("a: y"), "{c}");
        // Header only: grid regardless.
        let h = "| a | b |\n|---|---|\n";
        assert!(render_tables(h, TableMode::Cards).starts_with("```"));
    }

    #[test]
    fn mode_resolution() {
        assert_eq!(TableMode::Native.resolve(false), TableMode::Cards);
        assert_eq!(TableMode::Native.resolve(true), TableMode::Off);
        assert_eq!(TableMode::Auto.resolve(true), TableMode::Off);
        assert_eq!(TableMode::Cards.resolve(true), TableMode::Cards);
        assert_eq!(TableMode::parse("bogus"), TableMode::Auto);
    }

    #[test]
    fn options_line_ends_a_table_run() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n[OPTIONS: x | y]\n";
        let r = render_tables(t, TableMode::Cards);
        assert!(r.ends_with("[OPTIONS: x | y]\n"), "{r}");
    }
}
