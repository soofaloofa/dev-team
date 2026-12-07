//! Artifact export: Word (`.docx`, headings styled, 20,000-line cap), Markdown and HTML.
//! The docx is a minimal OOXML package written by hand (no Word dependency): headings map to the
//! built-in `Heading N` styles, bullets and numbers to list paragraphs, fenced code to a
//! monospace style.
use anyhow::{bail, Result};
use std::io::Write;

pub const MAX_DOCX_LINES: usize = 20_000;
pub const FORMATS: &[&str] = &["docx", "md", "html"];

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
}
