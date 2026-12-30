use super::SkipReason;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

pub fn extract_docx(path: &Path, max_body_bytes: usize) -> Result<String, SkipReason> {
    let file = File::open(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| SkipReason::Corrupt(e.to_string()))?;
    let entry = archive
        .by_name("word/document.xml")
        .map_err(|e| SkipReason::Corrupt(format!("missing word/document.xml: {e}")))?;

    let mut xml = String::new();
    entry
        .take((max_body_bytes as u64).saturating_mul(16).max(16 * 1024 * 1024))
        .read_to_string(&mut xml)
        .map_err(|e| SkipReason::Corrupt(e.to_string()))?;

    let mut out = String::new();
    extract_xml_text(&xml, b"w:t", &[b"w:p", b"w:tr"], &[b"w:tab", b"w:br"], &mut out, max_body_bytes)?;
    Ok(out)
}

pub fn extract_pptx(path: &Path, max_body_bytes: usize) -> Result<String, SkipReason> {
    let file = File::open(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| SkipReason::Corrupt(e.to_string()))?;

    let mut slides: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.len() {
        let name = archive
            .by_index(i)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .name()
            .to_owned();
        if let Some(num) = parse_slide_number(&name) {
            slides.push((num, name));
        }
    }
    slides.sort_by_key(|(num, name)| (*num, name.clone()));

    let mut out = String::new();
    for (_, name) in slides {
        if out.len() >= max_body_bytes {
            break;
        }
        let entry = archive
            .by_name(&name)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?;
        let mut xml = String::new();
        entry
            .take((max_body_bytes as u64).saturating_mul(16).max(16 * 1024 * 1024))
            .read_to_string(&mut xml)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?;

        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        extract_xml_text(&xml, b"a:t", &[b"a:p"], &[b"a:br"], &mut out, max_body_bytes)?;
    }

    Ok(out)
}

fn parse_slide_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("ppt/slides/slide")?;
    let num_str = rest.strip_suffix(".xml")?;
    num_str.parse::<u32>().ok()
}

fn extract_xml_text(
    xml: &str,
    text_tag: &[u8],
    break_close_tags: &[&[u8]],
    break_empty_tags: &[&[u8]],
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
                } else if break_close_tags.iter().any(|tag| name.as_ref() == *tag) {
                    push_separator(out, '\n');
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                if break_empty_tags.iter().any(|tag| name.as_ref() == *tag) {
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
        if last != '\n' && (sep == '\n' || last != ' ') {
            out.push(sep);
        }
    }
}
