use super::plain::strip_html;
use super::{ExtractedDoc, SectionSpan, SkipReason};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

pub fn extract_docx(path: &Path, max_body_bytes: usize) -> Result<ExtractedDoc, SkipReason> {
    let file = File::open(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| SkipReason::Corrupt(e.to_string()))?;

    let mut parts: Vec<(u8, String, Option<&'static str>)> = Vec::new();
    for i in 0..archive.len() {
        let name = archive
            .by_index(i)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .name()
            .to_owned();
        if name == "word/document.xml" {
            parts.push((0, name, None));
        } else if name.starts_with("word/header") && name.ends_with(".xml") {
            parts.push((1, name, Some("Header")));
        } else if name.starts_with("word/footer") && name.ends_with(".xml") {
            parts.push((2, name, Some("Footer")));
        } else if name == "word/footnotes.xml" {
            parts.push((3, name, Some("Footnotes")));
        } else if name == "word/endnotes.xml" {
            parts.push((4, name, Some("Endnotes")));
        } else if name == "word/comments.xml" {
            parts.push((5, name, Some("Comments")));
        }
    }

    if !parts.iter().any(|(_, n, _)| n == "word/document.xml") {
        return Err(SkipReason::Corrupt("missing word/document.xml".into()));
    }
    parts.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut out = String::new();
    let mut sections = Vec::new();
    let xml_cap = (max_body_bytes as u64).saturating_mul(16).max(16 * 1024 * 1024);

    for (_, name, label) in parts {
        if out.len() >= max_body_bytes {
            break;
        }
        let Ok(entry) = archive.by_name(&name) else {
            continue;
        };
        let mut xml = String::new();
        if entry.take(xml_cap).read_to_string(&mut xml).is_err() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let start = out.len();
        extract_xml_text(
            &xml,
            b"w:t",
            &[b"w:p", b"w:tr"],
            &[b"w:tc"],
            &[b"w:tab", b"w:br"],
            &mut out,
            max_body_bytes,
        )?;
        let end = out.len();
        if end > start {
            if let Some(sec_label) = label {
                sections.push(SectionSpan {
                    label: sec_label.to_owned(),
                    byte_start: start,
                    byte_end: end,
                });
            }
        }
    }

    Ok(ExtractedDoc {
        truncated: out.len() >= max_body_bytes,
        body: out,
        sections,
    })
}

pub fn extract_pptx(path: &Path, max_body_bytes: usize) -> Result<ExtractedDoc, SkipReason> {
    let file = File::open(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| SkipReason::Corrupt(e.to_string()))?;

    // (slide_num, kind_order: 0=slide 1=notes 2=comment, entry_name)
    let mut entries: Vec<(u32, u8, String)> = Vec::new();
    for i in 0..archive.len() {
        let name = archive
            .by_index(i)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .name()
            .to_owned();
        if let Some(num) = parse_numbered_xml(&name, "ppt/slides/slide") {
            entries.push((num, 0, name));
        } else if let Some(num) = parse_numbered_xml(&name, "ppt/notesSlides/notesSlide") {
            entries.push((num, 1, name));
        } else if let Some(num) = parse_numbered_xml(&name, "ppt/comments/comment") {
            entries.push((num, 2, name));
        }
    }
    entries.sort_by_key(|(num, kind, name)| (*num, *kind, name.clone()));

    let mut out = String::new();
    let mut sections = Vec::new();
    let xml_cap = (max_body_bytes as u64).saturating_mul(16).max(16 * 1024 * 1024);

    for (num, kind, name) in entries {
        if out.len() >= max_body_bytes {
            break;
        }
        let Ok(entry) = archive.by_name(&name) else {
            continue;
        };
        let mut xml = String::new();
        if entry.take(xml_cap).read_to_string(&mut xml).is_err() {
            continue;
        }

        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let start = out.len();
        let text_tag: &[u8] = if kind == 2 { b"p:text" } else { b"a:t" };
        extract_xml_text(&xml, text_tag, &[b"a:p"], &[], &[b"a:br"], &mut out, max_body_bytes)?;
        let end = out.len();
        if end > start {
            let label = match kind {
                0 => format!("Slide {num}"),
                1 => format!("Slide {num} · Notes"),
                _ => format!("Slide {num} · Comments"),
            };
            sections.push(SectionSpan {
                label,
                byte_start: start,
                byte_end: end,
            });
        }
    }

    Ok(ExtractedDoc {
        truncated: out.len() >= max_body_bytes,
        body: out,
        sections,
    })
}

/// Extract text from OpenDocument `.odt` / `.odp` (`content.xml`).
pub fn extract_odf_text(path: &Path, max_body_bytes: usize) -> Result<ExtractedDoc, SkipReason> {
    let file = File::open(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| SkipReason::Corrupt(e.to_string()))?;
    let entry = archive
        .by_name("content.xml")
        .map_err(|e| SkipReason::Corrupt(format!("missing content.xml: {e}")))?;

    let xml_cap = (max_body_bytes as u64).saturating_mul(16).max(16 * 1024 * 1024);
    let mut xml = String::new();
    entry
        .take(xml_cap)
        .read_to_string(&mut xml)
        .map_err(|e| SkipReason::Corrupt(e.to_string()))?;

    let mut out = String::new();
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut depth = 0usize;

    loop {
        if out.len() >= max_body_bytes {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let n = e.name();
                if matches!(n.as_ref(), b"text:p" | b"text:h" | b"text:span") {
                    depth += 1;
                }
            }
            Ok(Event::End(e)) => {
                let n = e.name();
                if matches!(n.as_ref(), b"text:p" | b"text:h" | b"text:span") {
                    depth = depth.saturating_sub(1);
                }
                if matches!(n.as_ref(), b"text:p" | b"text:h") {
                    push_separator(&mut out, '\n');
                } else if n.as_ref() == b"table:table-cell" {
                    push_separator(&mut out, '\t');
                }
            }
            Ok(Event::Empty(e)) if matches!(e.name().as_ref(), b"text:s" | b"text:tab") => {
                push_separator(&mut out, ' ');
            }
            Ok(Event::Text(e)) if depth > 0 => {
                if let Ok(txt) = e.unescape() {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(SkipReason::Corrupt(err.to_string())),
            _ => {}
        }
    }

    Ok(ExtractedDoc {
        truncated: out.len() >= max_body_bytes,
        body: out,
        sections: Vec::new(),
    })
}

/// Extract text from `.epub` chapters (`*.xhtml` / `*.html`).
pub fn extract_epub(path: &Path, max_body_bytes: usize) -> Result<ExtractedDoc, SkipReason> {
    let file = File::open(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| SkipReason::Corrupt(e.to_string()))?;

    let mut chapters: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        let name = archive
            .by_index(i)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .name()
            .to_owned();
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm") {
            chapters.push(name);
        }
    }
    chapters.sort();

    let mut out = String::new();
    let mut sections = Vec::new();
    for (idx, name) in chapters.into_iter().enumerate() {
        if out.len() >= max_body_bytes {
            break;
        }
        let Ok(entry) = archive.by_name(&name) else {
            continue;
        };
        let mut raw = String::new();
        if entry
            .take((max_body_bytes as u64).max(2 * 1024 * 1024))
            .read_to_string(&mut raw)
            .is_err()
        {
            continue;
        }
        let stripped = strip_html(&raw);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        let start = out.len();
        out.push_str(trimmed);
        let end = out.len();
        sections.push(SectionSpan {
            label: format!("Ch. {}", idx + 1),
            byte_start: start,
            byte_end: end,
        });
    }

    Ok(ExtractedDoc {
        truncated: out.len() >= max_body_bytes,
        body: out,
        sections,
    })
}

fn parse_numbered_xml(name: &str, prefix: &str) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?;
    let num_str = rest.strip_suffix(".xml")?;
    num_str.parse::<u32>().ok()
}

fn extract_xml_text(
    xml: &str,
    text_tag: &[u8],
    newline_close_tags: &[&[u8]],
    tab_close_tags: &[&[u8]],
    space_empty_tags: &[&[u8]],
    out: &mut String,
    max_body_bytes: usize,
) -> Result<(), SkipReason> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut in_text = false;

    loop {
        if out.len() >= max_body_bytes {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == text_tag => {
                in_text = true;
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.as_ref() == text_tag {
                    in_text = false;
                } else if newline_close_tags.iter().any(|tag| name.as_ref() == *tag) {
                    push_separator(out, '\n');
                } else if tab_close_tags.iter().any(|tag| name.as_ref() == *tag) {
                    push_separator(out, '\t');
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                if space_empty_tags.iter().any(|tag| name.as_ref() == *tag) {
                    push_separator(out, ' ');
                }
            }
            Ok(Event::Text(e)) if in_text => {
                let txt = e
                    .unescape()
                    .map_err(|err| SkipReason::Corrupt(err.to_string()))?;
                out.push_str(&txt);
            }
            Ok(Event::CData(e)) if in_text => {
                out.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(SkipReason::Corrupt(err.to_string())),
            _ => {}
        }
    }
    Ok(())
}

fn push_separator(out: &mut String, sep: char) {
    if let Some(last) = out.chars().last() {
        if last != '\n' && (sep == '\n' || (last != ' ' && last != '\t')) {
            out.push(sep);
        }
    }
}
