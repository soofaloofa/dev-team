//! Document-format readers: docx, pptx, xlsx, pdf, msg and AsciiDoc includes. Each returns
//! plain text plus a metadata object (`format`, `title`, `file_size`, `extension` and one of
//! `page_count` / `slide_count` / `sheet_count`, `truncated`).
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const MAX_PDF_PAGES: usize = 500;
pub const PDF_DEADLINE_SECS: u64 = 60;
pub const MAX_PART_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_TEXT_CHARS: usize = 4_000_000;
pub const MAX_XLSX_ROWS: usize = 200_000;

#[derive(Debug, Clone)]
pub struct Doc {
    pub text: String,
    pub meta: Value,
}

fn base_meta(path: &Path, format: &str, size: u64) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("format".into(), json!(format));
    m.insert(
        "title".into(),
        json!(path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()),
    );
    m.insert("file_size".into(), json!(size));
    m.insert(
        "extension".into(),
        json!(path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default()),
    );
    m
}

/// A `format:error` document describing why a binary file could not be read (never a panic).
pub fn error_doc(path: &Path, size: u64, what: &str, hint: &str) -> Doc {
    let mut m = base_meta(path, "error", size);
    m.insert("error".into(), json!(what));
    Doc {
        text: format!("[unreadable {}: {what}. {hint}]", path.display()),
        meta: Value::Object(m),
    }
}

type Zip = zip::ZipArchive<std::io::Cursor<Vec<u8>>>;

fn open_zip(bytes: Vec<u8>) -> Result<Zip> {
    zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| anyhow!("not a valid archive: {e}"))
}

fn zip_part(z: &mut Zip, name: &str) -> Result<Option<String>> {
    let f = match z.by_name(name) {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => bail!("{name}: {e}"),
    };
    if f.size() > MAX_PART_BYTES {
        bail!("{name} is too large");
    }
    let mut s = String::new();
    f.take(MAX_PART_BYTES)
        .read_to_string(&mut s)
        .with_context(|| format!("reading {name}"))?;
    Ok(Some(s))
}

fn parse_xml(s: &str) -> Result<roxmltree::Document<'_>> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..Default::default()
    };
    roxmltree::Document::parse_with_options(s, opts).map_err(|e| anyhow!("bad xml: {e}"))
}

fn local<'a>(n: &roxmltree::Node<'a, '_>) -> &'a str {
    n.tag_name().name()
}

/// Text of a paragraph-ish node: concatenates `t` runs, tabs and breaks.
fn run_text(p: roxmltree::Node) -> String {
    let mut s = String::new();
    for d in p.descendants() {
        match local(&d) {
            "t" if d.is_element() => s.push_str(d.text().unwrap_or("")),
            "tab" if d.is_element() => s.push('\t'),
            "br" | "cr" if d.is_element() => s.push('\n'),
            _ => {}
        }
    }
    s
}

pub fn read_docx(path: &Path, bytes: Vec<u8>) -> Result<Doc> {
    let size = bytes.len() as u64;
    let mut z = open_zip(bytes)?;
    let xml =
        zip_part(&mut z, "word/document.xml")?.ok_or_else(|| anyhow!("no word/document.xml"))?;
    let doc = parse_xml(&xml)?;
    let body = doc
        .descendants()
        .find(|n| n.is_element() && local(n) == "body")
        .ok_or_else(|| anyhow!("no body"))?;
    let mut out: Vec<String> = Vec::new();
    for ch in body.children().filter(|c| c.is_element()) {
        match local(&ch) {
            "p" => {
                let t = docx_para(ch);
                if !t.trim().is_empty() {
                    out.push(t);
                }
            }
            "tbl" => {
                for tr in ch
                    .descendants()
                    .filter(|n| n.is_element() && local(n) == "tr")
                {
                    let cells: Vec<String> = tr
                        .children()
                        .filter(|c| c.is_element() && local(c) == "tc")
                        .map(|tc| {
                            tc.descendants()
                                .filter(|n| n.is_element() && local(n) == "p")
                                .map(run_text)
                                .filter(|s| !s.trim().is_empty())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .collect();
                    if cells.iter().any(|c| !c.trim().is_empty()) {
                        out.push(cells.join(" | "));
                    }
                }
            }
            _ => {}
        }
    }
    let mut m = base_meta(path, "docx", size);
    m.insert("paragraph_count".into(), json!(out.len()));
    Ok(Doc {
        text: out.join("\n\n"),
        meta: Value::Object(m),
    })
}

fn docx_para(p: roxmltree::Node) -> String {
    let text = run_text(p);
    let style = p
        .descendants()
        .find(|n| n.is_element() && local(n) == "pStyle")
        .and_then(|n| {
            n.attributes()
                .find(|a| a.name() == "val")
                .map(|a| a.value().to_string())
        });
    if let Some(s) = style {
        let l = s.to_ascii_lowercase().replace(' ', "");
        if let Some(n) = l
            .strip_prefix("heading")
            .and_then(|x| x.parse::<usize>().ok())
        {
            if (1..=9).contains(&n) && !text.trim().is_empty() {
                return format!("{} {}", "#".repeat(n.min(6)), text.trim());
            }
        }
        if l == "title" && !text.trim().is_empty() {
            return format!("# {}", text.trim());
        }
    }
    text
}

fn num_in(name: &str) -> usize {
    name.chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

pub fn read_pptx(path: &Path, bytes: Vec<u8>) -> Result<Doc> {
    let size = bytes.len() as u64;
    let mut z = open_zip(bytes)?;
    let mut names: Vec<String> = z
        .file_names()
        .filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml"))
        .map(String::from)
        .collect();
    names.sort_by_key(|n| num_in(n.rsplit('/').next().unwrap_or(n)));
    let mut out = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let xml = zip_part(&mut z, n)?.unwrap_or_default();
        let doc = parse_xml(&xml)?;
        let paras: Vec<String> = doc
            .descendants()
            .filter(|d| d.is_element() && local(d) == "p")
            .map(run_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        out.push(format!("## Slide {}\n\n{}", i + 1, paras.join("\n")));
    }
    let mut m = base_meta(path, "pptx", size);
    m.insert("slide_count".into(), json!(names.len()));
    Ok(Doc {
        text: out.join("\n\n"),
        meta: Value::Object(m),
    })
}

fn col_index(r: &str) -> usize {
    let mut n = 0usize;
    for c in r.chars().take_while(|c| c.is_ascii_alphabetic()) {
        n = n * 26 + (c.to_ascii_uppercase() as usize - 'A' as usize + 1);
    }
    n.saturating_sub(1)
}

pub fn read_xlsx(path: &Path, bytes: Vec<u8>) -> Result<Doc> {
    let size = bytes.len() as u64;
    let mut z = open_zip(bytes)?;
    let wb = zip_part(&mut z, "xl/workbook.xml")?.ok_or_else(|| anyhow!("no xl/workbook.xml"))?;
    let rels = zip_part(&mut z, "xl/_rels/workbook.xml.rels")?.unwrap_or_default();
    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    if !rels.is_empty() {
        let d = parse_xml(&rels)?;
        for r in d
            .descendants()
            .filter(|n| n.is_element() && local(n) == "Relationship")
        {
            if let (Some(id), Some(t)) = (r.attribute("Id"), r.attribute("Target")) {
                let t = t.trim_start_matches('/');
                let t = if t.starts_with("xl/") {
                    t.to_string()
                } else {
                    format!("xl/{t}")
                };
                targets.insert(id.to_string(), t);
            }
        }
    }
    let mut shared: Vec<String> = Vec::new();
    if let Some(ss) = zip_part(&mut z, "xl/sharedStrings.xml")? {
        let d = parse_xml(&ss)?;
        for si in d
            .descendants()
            .filter(|n| n.is_element() && local(n) == "si")
        {
            shared.push(run_text(si));
        }
    }
    let wbd = parse_xml(&wb)?;
    let mut sheets: Vec<(String, String)> = Vec::new();
    for s in wbd
        .descendants()
        .filter(|n| n.is_element() && local(n) == "sheet")
    {
        let name = s.attribute("name").unwrap_or("Sheet").to_string();
        let rid = s
            .attributes()
            .find(|a| a.name() == "id")
            .map(|a| a.value().to_string())
            .unwrap_or_default();
        if let Some(t) = targets.get(&rid) {
            sheets.push((name, t.clone()));
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut rows_total = 0usize;
    let mut truncated = false;
    let mut counted = 0usize;
    for (name, target) in &sheets {
        if target.contains("/chartsheets/") {
            continue; // chartsheets carry no cells
        }
        let Some(xml) = zip_part(&mut z, target)? else {
            continue;
        };
        counted += 1;
        let d = parse_xml(&xml)?;
        for row in d
            .descendants()
            .filter(|n| n.is_element() && local(n) == "row")
        {
            let rnum = row
                .attribute("r")
                .and_then(|r| r.parse::<usize>().ok())
                .unwrap_or(0);
            let mut cells: Vec<String> = Vec::new();
            for c in row.children().filter(|n| n.is_element() && local(n) == "c") {
                let idx = c.attribute("r").map(col_index).unwrap_or(cells.len());
                let t = c.attribute("t").unwrap_or("");
                let v = c
                    .children()
                    .find(|n| n.is_element() && local(n) == "v")
                    .and_then(|n| n.text())
                    .unwrap_or("");
                let val = match t {
                    "s" => v
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| shared.get(i).cloned())
                        .unwrap_or_default(),
                    "inlineStr" => c
                        .children()
                        .find(|n| n.is_element() && local(n) == "is")
                        .map(run_text)
                        .unwrap_or_default(),
                    "b" => (if v == "1" { "TRUE" } else { "FALSE" }).to_string(),
                    _ => v.to_string(), // numbers and cached formula values (t="str" included)
                };
                while cells.len() < idx {
                    cells.push(String::new());
                }
                cells.push(val.trim().to_string());
            }
            while cells.last().is_some_and(|c| c.is_empty()) {
                cells.pop();
            }
            if cells.is_empty() {
                continue;
            }
            rows_total += 1;
            if rows_total > MAX_XLSX_ROWS {
                truncated = true;
                break;
            }
            out.push(format!("{name} · row {rnum}: {}", cells.join(" | ")));
        }
        if truncated {
            break;
        }
    }
    let mut m = base_meta(path, "xlsx", size);
    m.insert("sheet_count".into(), json!(counted));
    m.insert("truncated".into(), json!(truncated));
    Ok(Doc {
        text: out.join("\n"),
        meta: Value::Object(m),
    })
}

/// PDF text per page (`[page N]`), at most [`MAX_PDF_PAGES`] pages, bounded by a deadline.
/// Extraction runs on a worker thread so a pathological file cannot hang the caller beyond
/// [`PDF_DEADLINE_SECS`].
pub fn read_pdf(path: &Path, bytes: Vec<u8>) -> Result<Doc> {
    read_pdf_with(
        path,
        bytes,
        std::time::Duration::from_secs(PDF_DEADLINE_SECS),
    )
}

pub fn read_pdf_with(path: &Path, bytes: Vec<u8>, deadline: std::time::Duration) -> Result<Doc> {
    let size = bytes.len() as u64;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = (|| -> Result<(Vec<(u32, String)>, usize)> {
            let doc = lopdf::Document::load_mem(&bytes).map_err(|e| anyhow!("{e}"))?;
            if doc.is_encrypted() {
                bail!("encrypted PDF");
            }
            let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
            let total = pages.len();
            let mut v = Vec::new();
            for p in pages.into_iter().take(MAX_PDF_PAGES) {
                let t = doc.extract_text(&[p]).unwrap_or_default();
                v.push((p, t));
            }
            Ok((v, total))
        })();
        let _ = tx.send(r);
    });
    let (pages, total) = match rx.recv_timeout(deadline) {
        Ok(r) => r?,
        Err(_) => bail!("PDF extraction timed out"),
    };
    let text = pages
        .iter()
        .filter(|(_, t)| !t.trim().is_empty())
        .map(|(p, t)| format!("[page {p}]\n{}", t.trim()))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut m = base_meta(path, "pdf", size);
    m.insert("page_count".into(), json!(total));
    m.insert("truncated".into(), json!(total > MAX_PDF_PAGES));
    Ok(Doc {
        text,
        meta: Value::Object(m),
    })
}

fn msg_stream_text(
    cf: &mut cfb::CompoundFile<std::io::Cursor<Vec<u8>>>,
    prop: &str,
) -> Option<String> {
    for (suffix, wide) in [("001F", true), ("001E", false)] {
        let p = format!("/__substg1.0_{prop}{suffix}");
        if let Ok(mut s) = cf.open_stream(&p) {
            let mut b = Vec::new();
            if s.read_to_end(&mut b).is_err() {
                continue;
            }
            let t = if wide {
                let v: Vec<u16> = b
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                String::from_utf16_lossy(&v)
            } else {
                String::from_utf8_lossy(&b).to_string()
            };
            let t = t.trim_matches('\0').trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

fn msg_date(cf: &mut cfb::CompoundFile<std::io::Cursor<Vec<u8>>>) -> Option<String> {
    let mut b = Vec::new();
    cf.open_stream("/__properties_version1.0")
        .ok()?
        .read_to_end(&mut b)
        .ok()?;
    for e in b.get(32..)?.as_chunks::<16>().0 {
        let ty = u16::from_le_bytes([e[0], e[1]]);
        let id = u16::from_le_bytes([e[2], e[3]]);
        if ty == 0x0040 && (id == 0x0039 || id == 0x0E06) {
            let ft = u64::from_le_bytes(e[8..16].try_into().ok()?);
            let secs = (ft / 10_000_000) as i64 - 11_644_473_600;
            return chrono::DateTime::from_timestamp(secs, 0)
                .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string());
        }
    }
    None
}

pub fn read_msg(path: &Path, bytes: Vec<u8>) -> Result<Doc> {
    let size = bytes.len() as u64;
    let mut cf = cfb::CompoundFile::open(std::io::Cursor::new(bytes))
        .map_err(|e| anyhow!("not an Outlook message: {e}"))?;
    let mut lines = Vec::new();
    let subject = msg_stream_text(&mut cf, "0037");
    if let Some(s) = &subject {
        lines.push(format!("Subject: {s}"));
    }
    let from = msg_stream_text(&mut cf, "0C1A").or_else(|| msg_stream_text(&mut cf, "0065"));
    if let Some(s) = from {
        lines.push(format!("From: {s}"));
    }
    if let Some(d) = msg_date(&mut cf) {
        lines.push(format!("Date: {d}"));
    }
    if let Some(s) = msg_stream_text(&mut cf, "0E04") {
        lines.push(format!("To: {s}"));
    }
    if let Some(s) = msg_stream_text(&mut cf, "0E03") {
        lines.push(format!("Cc: {s}"));
    }
    let body = msg_stream_text(&mut cf, "1000").unwrap_or_default();
    let mut text = lines.join("\n");
    if !body.is_empty() {
        text.push_str("\n\n");
        text.push_str(&body.replace("\r\n", "\n"));
    }
    let mut m = base_meta(path, "msg", size);
    if let Some(s) = subject {
        m.insert("title".into(), json!(s));
    }
    Ok(Doc {
        text,
        meta: Value::Object(m),
    })
}

// ---------------------------------------------------------------- AsciiDoc includes

pub const ADOC_MAX_DEPTH: usize = 8;
pub const ADOC_MAX_INCLUDES: usize = 256;
pub const ADOC_MAX_INCLUDE_BYTES: u64 = 1_000_000;

struct AdocCtx<'a> {
    jail: PathBuf,
    allowed: &'a BTreeSet<PathBuf>,
    included: BTreeSet<PathBuf>,
    directives: usize,
    chars: usize,
}

/// Expand `include::target[attrs]` lines. An include may only pull in a file the scan already
/// selected (`allowed`, canonical paths) that lies inside the top document's directory; any
/// directive failing a check stays as written. Returns the text and the set of inlined targets.
pub fn expand_adoc(
    path: &Path,
    text: &str,
    allowed: &BTreeSet<PathBuf>,
) -> (String, BTreeSet<PathBuf>) {
    let Ok(real) = std::fs::canonicalize(path) else {
        return (text.to_string(), BTreeSet::new());
    };
    let jail = real.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut ctx = AdocCtx {
        jail,
        allowed,
        included: BTreeSet::new(),
        directives: 0,
        chars: text.len(),
    };
    let mut stack = vec![real.clone()];
    let out = adoc_expand(text, &real, &mut stack, &mut ctx);
    (out, ctx.included)
}

fn adoc_expand(text: &str, from: &Path, stack: &mut Vec<PathBuf>, ctx: &mut AdocCtx) -> String {
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let t = line.trim_end_matches(['\n', '\r']);
        if let Some(rest) = t.strip_prefix("include::") {
            if let Some(b) = rest.find('[') {
                if rest.ends_with(']') {
                    if let Some(body) = adoc_include(&rest[..b], from, stack, ctx) {
                        out.push_str(&body);
                        if !body.ends_with('\n') {
                            out.push('\n');
                        }
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
    }
    out
}

fn adoc_include(
    target: &str,
    from: &Path,
    stack: &mut Vec<PathBuf>,
    ctx: &mut AdocCtx,
) -> Option<String> {
    if stack.len() > ADOC_MAX_DEPTH {
        return None;
    }
    if target.is_empty()
        || target.contains('{')
        || target.contains(":/")
        || regex::Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:")
            .unwrap()
            .is_match(target)
        || Path::new(target).is_absolute()
    {
        return None;
    }
    ctx.directives += 1;
    if ctx.directives > ADOC_MAX_INCLUDES {
        return None;
    }
    let cand = from.parent()?.join(target);
    let real = std::fs::canonicalize(&cand).ok()?;
    if !real.starts_with(&ctx.jail) || !ctx.allowed.contains(&real) || stack.contains(&real) {
        return None;
    }
    // no dot-named component below the jail
    let rel = real.strip_prefix(&ctx.jail).ok()?;
    if rel
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    {
        return None;
    }
    let md = std::fs::metadata(&real).ok()?;
    if !md.is_file() || md.len() > ADOC_MAX_INCLUDE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&real).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let body = String::from_utf8_lossy(&bytes).to_string();
    ctx.chars += body.len();
    if ctx.chars > MAX_TEXT_CHARS {
        return None;
    }
    ctx.included.insert(real.clone());
    stack.push(real.clone());
    let r = adoc_expand(&body, &real, stack, ctx);
    stack.pop();
    Some(r)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use std::io::Write;

    pub fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        for (n, c) in files {
            w.start_file(*n, o).unwrap();
            w.write_all(c.as_bytes()).unwrap();
        }
        w.finish().unwrap().into_inner()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::zip_of;
    use super::*;

    const W: &str = "xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"";

    #[test]
    fn docx_headings_and_tables() {
        let doc = format!(
            "<w:document {W}><w:body>\
             <w:p><w:pPr><w:pStyle w:val=\"Heading2\"/></w:pPr><w:r><w:t>Intro</w:t></w:r></w:p>\
             <w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>world</w:t></w:r></w:p>\
             <w:tbl><w:tr><w:tc><w:p><w:r><w:t>a</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>b</w:t></w:r></w:p></w:tc></w:tr></w:tbl>\
             </w:body></w:document>"
        );
        let d = read_docx(Path::new("x.docx"), zip_of(&[("word/document.xml", &doc)])).unwrap();
        assert!(d.text.contains("## Intro"), "{}", d.text);
        assert!(d.text.contains("Hello world") && d.text.contains("a | b"));
        assert_eq!(d.meta["format"], "docx");
    }

    #[test]
    fn pptx_slides() {
        let s = |t: &str| {
            format!(
                "<p:sld xmlns:p=\"p\" xmlns:a=\"a\"><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:sld>"
            )
        };
        let d = read_pptx(
            Path::new("x.pptx"),
            zip_of(&[
                ("ppt/slides/slide10.xml", &s("ten")),
                ("ppt/slides/slide2.xml", &s("two")),
                ("ppt/slides/slide1.xml", &s("one")),
            ]),
        )
        .unwrap();
        assert!(d.text.starts_with("## Slide 1\n\none"), "{}", d.text);
        assert!(d.text.find("two").unwrap() < d.text.find("ten").unwrap());
        assert_eq!(d.meta["slide_count"], 3);
    }

    #[test]
    fn xlsx_rows_shared_formula_and_chartsheet() {
        let wb = "<workbook xmlns:r=\"r\"><sheets><sheet name=\"Data\" r:id=\"rId1\"/><sheet name=\"Chart\" r:id=\"rId2\"/></sheets></workbook>";
        let rels = "<Relationships><Relationship Id=\"rId1\" Target=\"worksheets/sheet1.xml\"/><Relationship Id=\"rId2\" Target=\"chartsheets/sheet1.xml\"/></Relationships>";
        let ss = "<sst><si><t>name</t></si><si><t>qty</t></si></sst>";
        let sh = "<worksheet><sheetData>\
            <row r=\"1\"><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"B1\" t=\"s\"><v>1</v></c></row>\
            <row r=\"2\"><c r=\"A2\" t=\"str\"><f>x</f><v>cached</v></c><c r=\"C2\"><v>42</v></c></row>\
            <row r=\"3\"></row></sheetData></worksheet>";
        let d = read_xlsx(
            Path::new("x.xlsx"),
            zip_of(&[
                ("xl/workbook.xml", wb),
                ("xl/_rels/workbook.xml.rels", rels),
                ("xl/sharedStrings.xml", ss),
                ("xl/worksheets/sheet1.xml", sh),
                ("xl/chartsheets/sheet1.xml", "<chartsheet/>"),
            ]),
        )
        .unwrap();
        assert_eq!(
            d.text,
            "Data · row 1: name | qty\nData · row 2: cached |  | 42"
        );
        assert_eq!(d.meta["sheet_count"], 1);
    }

    #[test]
    fn pdf_pages_and_garbage() {
        use lopdf::{dictionary, Document, Object, Stream};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font =
            doc.add_object(dictionary! {"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Courier"});
        let res = doc.add_object(dictionary! {"Font"=>dictionary!{"F1"=>font}});
        let mut kids = vec![];
        for t in ["first page", "second page"] {
            let content = format!("BT /F1 12 Tf 10 100 Td ({t}) Tj ET");
            let cid = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
            let pid = doc.add_object(dictionary! {"Type"=>"Page","Parent"=>pages_id,"Contents"=>cid,"MediaBox"=>vec![0.into(),0.into(),200.into(),200.into()],"Resources"=>res});
            kids.push(Object::Reference(pid));
        }
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {"Type"=>"Pages","Kids"=>kids,"Count"=>2}),
        );
        let cat = doc.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages_id});
        doc.trailer.set("Root", cat);
        let mut buf = Vec::new();
        doc.save_to(&mut buf).unwrap();
        let d = read_pdf(Path::new("x.pdf"), buf).unwrap();
        assert!(
            d.text.contains("[page 1]") && d.text.contains("first page"),
            "{}",
            d.text
        );
        assert!(d.text.contains("[page 2]") && d.text.contains("second page"));
        assert_eq!(d.meta["page_count"], 2);
        assert!(read_pdf(Path::new("bad.pdf"), b"not a pdf".to_vec()).is_err());
    }

    #[test]
    fn msg_headers_and_body() {
        let mut cf = cfb::CompoundFile::create(std::io::Cursor::new(Vec::new())).unwrap();
        let w16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
        for (p, v) in [
            ("0037", "Hello"),
            ("0C1A", "Ann"),
            ("0E04", "Bob"),
            ("0E03", "Cy"),
            ("1000", "Body text\r\nline2"),
        ] {
            let mut s = cf.create_stream(format!("/__substg1.0_{p}001F")).unwrap();
            s.write_all(&w16(v)).unwrap();
        }
        use std::io::Write;
        let bytes = cf.into_inner().into_inner();
        let d = read_msg(Path::new("m.msg"), bytes).unwrap();
        assert!(
            d.text
                .starts_with("Subject: Hello\nFrom: Ann\nTo: Bob\nCc: Cy\n\nBody text\nline2"),
            "{}",
            d.text
        );
        assert_eq!(d.meta["title"], "Hello");
        assert!(read_msg(Path::new("m.msg"), vec![1, 2, 3]).is_err());
    }

    #[test]
    fn adoc_includes_are_fenced() {
        let d = tempfile::tempdir().unwrap();
        let r = std::fs::canonicalize(d.path()).unwrap();
        std::fs::create_dir_all(r.join("parts")).unwrap();
        std::fs::write(r.join("main.adoc"), "= T\ninclude::parts/a.adoc[]\ninclude::parts/b.adoc[]\ninclude::../x.adoc[]\ninclude::https://e.com/z[]\n").unwrap();
        std::fs::write(r.join("parts/a.adoc"), "A text\ninclude::c.adoc[]\n").unwrap();
        std::fs::write(r.join("parts/c.adoc"), "C text\ninclude::a.adoc[]\n").unwrap();
        std::fs::write(r.join("parts/b.adoc"), "B hidden").unwrap();
        let allowed: BTreeSet<PathBuf> = [
            r.join("main.adoc"),
            r.join("parts/a.adoc"),
            r.join("parts/c.adoc"),
        ]
        .into();
        let txt = std::fs::read_to_string(r.join("main.adoc")).unwrap();
        let (out, inc) = expand_adoc(&r.join("main.adoc"), &txt, &allowed);
        assert!(out.contains("A text\nC text\ninclude::a.adoc[]"), "{out}"); // cycle left as text
        assert!(out.contains("include::parts/b.adoc[]") && !out.contains("B hidden")); // not in walk set
        assert!(out.contains("include::../x.adoc[]") && out.contains("include::https://e.com/z[]"));
        assert_eq!(inc.len(), 2);
    }

    #[test]
    fn error_doc_is_not_a_panic() {
        let d = error_doc(Path::new("r.pdf"), 3, "boom", "install a PDF viewer");
        assert_eq!(d.meta["format"], "error");
        assert!(d.text.contains("boom"));
    }
}
