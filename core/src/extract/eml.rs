use super::plain::{decode_bytes, strip_html};
use super::SkipReason;
use std::path::Path;

/// Lightweight `.eml` email extractor (Subject/From/To/Date headers + plain/HTML text body).
pub fn extract(path: &Path) -> Result<String, SkipReason> {
    let bytes = std::fs::read(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let raw = decode_bytes(&bytes)?;

    let (headers_part, body_part) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .unwrap_or((raw.as_str(), ""));

    let mut out = String::new();
    let mut is_html = false;
    for line in headers_part.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("subject:")
            || lower.starts_with("from:")
            || lower.starts_with("to:")
            || lower.starts_with("date:")
        {
            out.push_str(line.trim());
            out.push('\n');
        }
        if lower.starts_with("content-type:") && lower.contains("text/html") {
            is_html = true;
        }
    }

    if !body_part.trim().is_empty() {
        out.push('\n');
        if is_html || body_part.contains("<html") || body_part.contains("<body") {
            out.push_str(&strip_html(body_part));
        } else {
            out.push_str(body_part.trim());
        }
    }

    Ok(out)
}
