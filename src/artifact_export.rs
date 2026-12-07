//! Artifact export: Word (`.docx`, headings styled, 20,000-line cap), Markdown and HTML.
//! The docx is a minimal OOXML package written by hand (no Word dependency): headings map to the
//! built-in `Heading N` styles, bullets and numbers to list paragraphs, fenced code to a
//! monospace style.
use anyhow::{bail, Result};
use std::io::Write;

pub const MAX_DOCX_LINES: usize = 20_000;
pub const FORMATS: &[&str] = &["docx", "md", "html", "xlsx"];

fn esc(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\t'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn run(text: &str, bold: bool, mono: bool) -> String {
    let mut pr = String::new();
    if bold {
        pr.push_str("<w:b/>");
    }
    if mono {
        pr.push_str("<w:rFonts w:ascii=\"Courier New\" w:hAnsi=\"Courier New\"/>");
    }
    let pr = if pr.is_empty() {
        String::new()
    } else {
        format!("<w:rPr>{pr}</w:rPr>")
    };
    format!(
        "<w:r>{pr}<w:t xml:space=\"preserve\">{}</w:t></w:r>",
        esc(text)
    )
}

/// Inline `**bold**` and `` `code` `` spans.
fn inline(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let b = rest.find("**");
        let c = rest.find('`');
        match (b, c) {
            (Some(i), c) if c.is_none_or(|j| i < j) => {
                if let Some(end) = rest[i + 2..].find("**") {
                    out.push_str(&run(&rest[..i], false, false));
                    out.push_str(&run(&rest[i + 2..i + 2 + end], true, false));
                    rest = &rest[i + 4 + end..];
                    continue;
                }
            }
            (_, Some(j)) => {
                if let Some(end) = rest[j + 1..].find('`') {
                    out.push_str(&run(&rest[..j], false, false));
                    out.push_str(&run(&rest[j + 1..j + 1 + end], false, true));
                    rest = &rest[j + 2 + end..];
                    continue;
                }
            }
            _ => {}
        }
        out.push_str(&run(rest, false, false));
        break;
    }
    out
}

fn para(style: Option<&str>, inner: &str) -> String {
    let ppr = style
        .map(|s| format!("<w:pPr><w:pStyle w:val=\"{s}\"/></w:pPr>"))
        .unwrap_or_default();
    format!("<w:p>{ppr}{inner}</w:p>")
}

/// Convert markdown-ish text (also fine for plain text) to the `<w:body>` paragraphs.
pub fn body_xml(text: &str) -> Result<String> {
    if text.lines().count() > MAX_DOCX_LINES {
        bail!("too long for a Word export ({} line cap)", MAX_DOCX_LINES);
    }
    let mut out = String::new();
    let mut in_code = false;
    for line in text.lines() {
        let t = line.trim_end();
        if t.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            out.push_str(&para(Some("Code"), &run(t, false, true)));
            continue;
        }
        if t.trim().is_empty() {
            continue;
        }
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            out.push_str(&para(
                Some(&format!("Heading{hashes}")),
                &inline(t[hashes..].trim()),
            ));
        } else if let Some(r) = t
            .trim_start()
            .strip_prefix("- ")
            .or_else(|| t.trim_start().strip_prefix("* "))
        {
            out.push_str(&para(Some("ListBullet"), &inline(r)));
        } else if t
            .trim_start()
            .split_once(". ")
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        {
            out.push_str(&para(
                Some("ListNumber"),
                &inline(t.trim_start().split_once(". ").unwrap().1),
            ));
        } else {
            out.push_str(&para(None, &inline(t)));
        }
    }
    Ok(out)
}

const CT: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/></Types>"#;
const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
const DOC_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;

fn styles() -> String {
    let mut s = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>"#,
    );
    for n in 1..=6 {
        let sz = [40, 32, 28, 26, 24, 22][n - 1];
        s.push_str(&format!(
            "<w:style w:type=\"paragraph\" w:styleId=\"Heading{n}\"><w:name w:val=\"heading {n}\"/><w:basedOn w:val=\"Normal\"/><w:next w:val=\"Normal\"/><w:pPr><w:keepNext/><w:spacing w:before=\"240\" w:after=\"80\"/><w:outlineLvl w:val=\"{}\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"{sz}\"/></w:rPr></w:style>",
            n - 1
        ));
    }
    s.push_str(r#"<w:style w:type="paragraph" w:styleId="ListBullet"><w:name w:val="List Bullet"/><w:basedOn w:val="Normal"/><w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="ListNumber"><w:name w:val="List Number"/><w:basedOn w:val="Normal"/><w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="Code"><w:name w:val="Code"/><w:basedOn w:val="Normal"/><w:pPr><w:shd w:val="clear" w:fill="F2F2F2"/></w:pPr></w:style></w:styles>"#);
    s
}

/// Build the `.docx` bytes: a title paragraph then the converted body.
pub fn to_docx(title: &str, text: &str) -> Result<Vec<u8>> {
    let body = body_xml(text)?;
    let doc = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{}{}<w:sectPr/></w:body></w:document>",
        para(Some("Heading1"), &run(title, false, false)),
        body
    );
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (n, c) in [
        ("[Content_Types].xml", CT.to_string()),
        ("_rels/.rels", RELS.to_string()),
        ("word/_rels/document.xml.rels", DOC_RELS.to_string()),
        ("word/styles.xml", styles()),
        ("word/document.xml", doc),
    ] {
        z.start_file(n, o)?;
        z.write_all(c.as_bytes())?;
    }
    Ok(z.finish()?.into_inner())
}

pub const XLSX_MAX_TABLES: usize = 50;
pub const XLSX_MAX_CELLS: usize = 65_536;
pub const XLSX_MAX_CHARS: usize = 1_000_000;

fn split_row(line: &str) -> Vec<String> {
    let t = line.trim().trim_start_matches('|').trim_end_matches('|');
    t.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_divider(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.contains('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// `(sheet name, rows)` for every pipe table in `text`, named after the nearest heading.
pub fn pipe_tables(text: &str) -> Vec<(String, Vec<Vec<String>>)> {
    let lines: Vec<&str> = text.lines().collect();
    let (mut out, mut heading, mut i) = (vec![], String::new(), 0);
    let mut in_fence = false;
    while i < lines.len() {
        let l = lines[i];
        if l.trim_start().starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence {
            if l.trim_start().starts_with('#') {
                heading = l.trim_start().trim_start_matches('#').trim().to_string();
            } else if l.contains('|') && i + 1 < lines.len() && is_divider(lines[i + 1]) {
                let mut rows = vec![split_row(l)];
                i += 2;
                while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                    rows.push(split_row(lines[i]));
                    i += 1;
                }
                out.push((heading.clone(), rows));
                continue;
            }
        }
        i += 1;
    }
    out
}

fn sheet_name(raw: &str, n: usize, used: &mut Vec<String>) -> String {
    let mut base: String = raw
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\') && !c.is_control())
        .collect::<String>()
        .trim()
        .trim_matches('\'')
        .chars()
        .take(31)
        .collect();
    if base.is_empty() {
        base = format!("Table {n}");
    }
    let mut cand = base.clone();
    let mut k = 2;
    while used.iter().any(|u| u.eq_ignore_ascii_case(&cand)) {
        let suf = format!(" ({k})");
        cand = format!(
            "{}{suf}",
            base.chars().take(31 - suf.len()).collect::<String>()
        );
        k += 1;
    }
    used.push(cand.clone());
    cand
}

fn col_name(mut i: usize) -> String {
    let mut s = String::new();
    loop {
        s.insert(0, (b'A' + (i % 26) as u8) as char);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    s
}

/// Build an `.xlsx` with one sheet per pipe table. Every cell is an inline string, so a value that
/// starts with `=`, `+`, `-` or `@` is never a formula. Limits: 50 tables, 65,536 cells,
/// 1,000,000 characters.
pub fn to_xlsx(text: &str) -> Result<Vec<u8>> {
    let tables = pipe_tables(text);
    if tables.is_empty() {
        bail!("no pipe tables found to export");
    }
    if tables.len() > XLSX_MAX_TABLES {
        bail!(
            "{} tables found; at most {XLSX_MAX_TABLES} can be exported",
            tables.len()
        );
    }
    let cells: usize = tables
        .iter()
        .map(|t| t.1.iter().map(|r| r.len()).sum::<usize>())
        .sum();
    let chars: usize = tables
        .iter()
        .map(|t| {
            t.1.iter()
                .flatten()
                .map(|c| c.chars().count())
                .sum::<usize>()
        })
        .sum();
    if cells > XLSX_MAX_CELLS {
        bail!("{cells} cells found; at most {XLSX_MAX_CELLS} can be exported");
    }
    if chars > XLSX_MAX_CHARS {
        bail!("{chars} characters found; at most {XLSX_MAX_CHARS} can be exported");
    }
    let mut used = vec![];
    let names: Vec<String> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| sheet_name(&t.0, i + 1, &mut used))
        .collect();
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut put = |n: &str, c: String| -> Result<()> {
        z.start_file(n, o)?;
        z.write_all(c.as_bytes())?;
        Ok(())
    };
    let head = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>";
    let overrides: String = (1..=tables.len())
        .map(|i| format!("<Override PartName=\"/xl/worksheets/sheet{i}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"))
        .collect();
    put("[Content_Types].xml", format!("{head}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>{overrides}</Types>"))?;
    put("_rels/.rels", format!("{head}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"))?;
    let sheets: String = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            format!(
                "<sheet name=\"{}\" sheetId=\"{}\" r:id=\"rId{}\"/>",
                esc(n),
                i + 1,
                i + 1
            )
        })
        .collect();
    put("xl/workbook.xml", format!("{head}<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets>{sheets}</sheets></workbook>"))?;
    let rels: String = (1..=tables.len())
        .map(|i| format!("<Relationship Id=\"rId{i}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{i}.xml\"/>"))
        .collect();
    put("xl/_rels/workbook.xml.rels", format!("{head}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{rels}</Relationships>"))?;
    for (i, (_, rows)) in tables.iter().enumerate() {
        let mut data = String::new();
        for (r, row) in rows.iter().enumerate() {
            data.push_str(&format!("<row r=\"{}\">", r + 1));
            for (c, cell) in row.iter().enumerate() {
                data.push_str(&format!(
                    "<c r=\"{}{}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                    col_name(c),
                    r + 1,
                    esc(cell)
                ));
            }
            data.push_str("</row>");
        }
        put(
            &format!("xl/worksheets/sheet{}.xml", i + 1),
            format!("{head}<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>{data}</sheetData></worksheet>"),
        )?;
    }
    Ok(z.finish()?.into_inner())
}

/// Export an artifact in `format` (`docx`, `md` or `html`). Returns (bytes, file extension).
pub fn export(
    name: &str,
    kind: &str,
    content: &str,
    format: &str,
) -> Result<(Vec<u8>, &'static str)> {
    match format {
        "docx" => {
            if kind == "html" || kind == "widget" || kind == "svg" {
                // markup is exported as its visible text, not as raw tags
                let t = crate::knowledge::readers::html_to_text(content);
                return Ok((to_docx(name, &t)?, "docx"));
            }
            Ok((to_docx(name, content)?, "docx"))
        }
        "xlsx" => Ok((to_xlsx(content)?, "xlsx")),
        "md" | "markdown" => Ok((format!("# {name}\n\n{content}\n").into_bytes(), "md")),
        "html" => {
            let body = match kind {
                "html" | "widget" | "svg" => content.to_string(),
                _ => format!("<pre>{}</pre>", esc(content)),
            };
            Ok((
                format!(
                    "<!doctype html><meta charset=\"utf-8\"><title>{}</title>\n{body}\n",
                    esc(name)
                )
                .into_bytes(),
                "html",
            ))
        }
        o => bail!("unknown export format `{o}` (docx, md, html)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn part(bytes: Vec<u8>, name: &str) -> String {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut s = String::new();
        z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn docx_has_styled_headings_lists_code_and_reads_back() {
        let md = "# Plan\n\nIntro with **bold** and `code`.\n\n## Steps\n- one\n- two\n1. first\n\n```\nlet x = 1 < 2;\n```\n";
        let b = to_docx("My Doc", md).unwrap();
        let doc = part(b.clone(), "word/document.xml");
        assert!(doc.contains("w:val=\"Heading1\"") && doc.contains("w:val=\"Heading2\""));
        assert!(
            doc.contains("ListBullet")
                && doc.contains("ListNumber")
                && doc.contains("w:val=\"Code\"")
        );
        assert!(doc.contains("<w:b/>") && doc.contains("Courier New") && doc.contains("1 &lt; 2"));
        assert!(part(b.clone(), "word/styles.xml").contains("Heading6"));
        // the knowledge reader parses our own output: headings come back as '#'
        let d = crate::knowledge::formats::read_docx(std::path::Path::new("x.docx"), b).unwrap();
        assert!(
            d.text.contains("# My Doc")
                && d.text.contains("## Steps")
                && d.text.contains("Intro with bold and code."),
            "{}",
            d.text
        );
    }

    #[test]
    fn line_cap_and_formats() {
        let big = "x\n".repeat(MAX_DOCX_LINES + 1);
        assert!(to_docx("t", &big).is_err());
        assert!(to_docx("t", &"x\n".repeat(MAX_DOCX_LINES)).is_ok());
        let (b, ext) = export("N", "markdown", "hi", "md").unwrap();
        assert_eq!(
            (String::from_utf8(b).unwrap().as_str(), ext),
            ("# N\n\nhi\n", "md")
        );
        let (h, _) = export("N<", "text", "a<b", "html").unwrap();
        let h = String::from_utf8(h).unwrap();
        assert!(h.contains("a&lt;b") && h.contains("N&lt;"));
        let (d, _) = export("N", "html", "<p>para <b>one</b></p>", "docx").unwrap();
        assert!(part(d, "word/document.xml").contains("para one"));
        assert!(export("N", "text", "x", "pdf").is_err());
    }

    #[test]
    fn xlsx_sheets_per_table_text_cells_and_limits() {
        let md = "# Costs\n\n| item | cost |\n|---|---|\n| =SUM(A1) | +5 |\n| -2 | @x |\n\n## Notes\n\n| a |\n|---|\n| b |\n";
        let t = pipe_tables(md);
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].0.as_str(), t[0].1.len()), ("Costs", 3));
        let (bytes, ext) = export("N", "markdown", md, "xlsx").unwrap();
        assert_eq!(ext, "xlsx");
        let wb = part(bytes.clone(), "xl/workbook.xml");
        assert!(wb.contains("name=\"Costs\"") && wb.contains("name=\"Notes\""));
        let s1 = part(bytes, "xl/worksheets/sheet1.xml");
        assert!(s1.contains("t=\"inlineStr\"") && s1.contains("=SUM(A1)") && !s1.contains("<f>"));
        assert!(to_xlsx("no tables here").is_err());
        let many: String = (0..51)
            .map(|i| format!("# t{i}\n| a |\n|---|\n| b |\n\n"))
            .collect();
        assert!(to_xlsx(&many).is_err());
        let wide = format!(
            "| {} |\n|{}|\n| x |\n",
            ["c"; 3].join(" | "),
            "---|".repeat(3)
        );
        assert!(to_xlsx(&wide).is_ok());
        let cells: String = format!("| a |\n|---|\n{}", "| x |\n".repeat(XLSX_MAX_CELLS));
        assert!(to_xlsx(&cells).is_err());
        assert_eq!(col_name(0), "A");
        assert_eq!(col_name(26), "AA");
    }
}
