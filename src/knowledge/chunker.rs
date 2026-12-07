//! Overlapping chunker. Sizes are in estimated tokens: a space-separated word is 1.3, a
//! character of an unspaced script (CJK, kana, Thai, ...) is 1.
use std::ops::Range;

pub const CHUNK_TOKEN_SIZE: f64 = 800.0;
pub const CHUNK_OVERLAP: f64 = 200.0;

fn unspaced(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        | 0x0E00..=0x0EFF | 0x1000..=0x109F | 0x1780..=0x17FF | 0xFF00..=0xFFEF)
}

struct Atom {
    range: Range<usize>,
    weight: f64,
}

fn atoms(text: &str) -> Vec<Atom> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let flush = |out: &mut Vec<Atom>, s: usize, e: usize| {
        if e > s {
            out.push(Atom {
                range: s..e,
                weight: 1.3,
            });
        }
    };
    for (i, c) in text.char_indices() {
        if c.is_whitespace() {
            if let Some(s) = start.take() {
                flush(&mut out, s, i);
            }
        } else if unspaced(c) {
            if let Some(s) = start.take() {
                flush(&mut out, s, i);
            }
            out.push(Atom {
                range: i..i + c.len_utf8(),
                weight: 1.0,
            });
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        flush(&mut out, s, text.len());
    }
    out
}

/// Estimated token count of `text`.
pub fn estimate_tokens(text: &str) -> usize {
    atoms(text).iter().map(|a| a.weight).sum::<f64>().ceil() as usize
}

/// Split `text` into overlapping chunks of about `size` estimated tokens, each overlapping the
/// previous by about `overlap`. Empty/whitespace text yields no chunks.
pub fn chunk(text: &str, size: f64, overlap: f64) -> Vec<String> {
    let at = atoms(text);
    if at.is_empty() {
        return vec![];
    }
    let size = size.max(2.0);
    let overlap = overlap.clamp(0.0, size / 2.0);
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < at.len() {
        let mut w = 0.0;
        let mut j = i;
        while j < at.len() && (w + at[j].weight <= size || j == i) {
            w += at[j].weight;
            j += 1;
        }
        out.push(text[at[i].range.start..at[j - 1].range.end].to_string());
        if j >= at.len() {
            break;
        }
        // Step back by `overlap` weight, always making forward progress.
        let mut back = 0.0;
        let mut k = j;
        while k > i + 1 && back + at[k - 1].weight <= overlap {
            back += at[k - 1].weight;
            k -= 1;
        }
        i = if k > i { k } else { j };
    }
    out
}

pub fn default_chunks(text: &str) -> Vec<String> {
    chunk(text, CHUNK_TOKEN_SIZE, CHUNK_OVERLAP)
}

/// Split slide-deck text (`## Slide N` sections) one slide per chunk; slides over the chunk size
/// are split further.
pub fn chunk_slides(text: &str) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with("## Slide ") || sections.is_empty() {
            sections.push(String::new());
        }
        let cur = sections.last_mut().unwrap();
        cur.push_str(line);
        cur.push('\n');
    }
    sections
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .flat_map(|s| {
            if estimate_tokens(&s) as f64 > CHUNK_TOKEN_SIZE {
                default_chunks(&s)
            } else {
                vec![s.trim_end().to_string()]
            }
        })
        .collect()
}

/// Chunk by content shape: slide decks split per slide, everything else by size.
pub fn chunks_for(text: &str) -> Vec<String> {
    if text.starts_with("## Slide 1\n") {
        chunk_slides(text)
    } else {
        default_chunks(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_one_chunk() {
        assert_eq!(
            default_chunks("hello  world\nfoo"),
            vec!["hello  world\nfoo"]
        );
        assert!(default_chunks("   \n ").is_empty());
    }

    #[test]
    fn long_text_overlaps_and_covers() {
        let words: Vec<String> = (0..2000).map(|i| format!("w{i}")).collect();
        let text = words.join(" ");
        let cs = default_chunks(&text);
        assert!(cs.len() >= 3, "{}", cs.len());
        assert!(cs[0].starts_with("w0 "));
        assert!(cs.last().unwrap().ends_with("w1999"));
        // Consecutive chunks share words.
        let a: Vec<&str> = cs[0].split(' ').collect();
        let b: Vec<&str> = cs[1].split(' ').collect();
        assert!(a.contains(&b[0]), "no overlap");
        for c in &cs {
            assert!(estimate_tokens(c) <= 801);
        }
    }

    #[test]
    fn cjk_counts_per_char() {
        let t = "日本語".repeat(500); // 1500 chars
        assert_eq!(estimate_tokens(&t), 1500);
        let cs = default_chunks(&t);
        assert!(cs.len() >= 2);
        assert!(cs.iter().all(|c| estimate_tokens(c) <= 800));
    }

    #[test]
    fn always_progresses() {
        let cs = chunk("a b c d e f g h", 3.0, 100.0);
        assert!(cs.len() >= 2 && cs.len() < 20);
    }

    #[test]
    fn slides_split_per_section() {
        let t = "## Slide 1\n\nalpha\n\n## Slide 2\n\nbeta gamma";
        assert_eq!(
            chunks_for(t),
            vec!["## Slide 1\n\nalpha", "## Slide 2\n\nbeta gamma"]
        );
        assert_eq!(chunks_for("plain text"), vec!["plain text"]);
    }
}
