use super::SkipReason;
use encoding_rs::{UTF_16BE, UTF_16LE, WINDOWS_1252};
use std::path::Path;

const BINARY_PROBE_BYTES: usize = 8192;

/// Decode plain text with proper UTF-8, UTF-16LE/BE BOM, and Windows-1252 handling.
pub fn decode_bytes(bytes: &[u8]) -> Result<String, SkipReason> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, _) = UTF_16LE.decode(&bytes[2..]);
        return Ok(cow.into_owned());
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, _) = UTF_16BE.decode(&bytes[2..]);
        return Ok(cow.into_owned());
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);

    let probe_len = body.len().min(BINARY_PROBE_BYTES);
    if probe_len > 0 {
        // Detect BOM-less UTF-16LE ASCII text (alternating ASCII + NUL) vs genuine binary.
        let nul_count = body[..probe_len].iter().filter(|&&b| b == 0).count();
        if nul_count * 100 > probe_len {
            if looks_like_utf16le(&body[..probe_len]) {
                let (cow, _, _) = UTF_16LE.decode(body);
                return Ok(cow.into_owned());
            }
            return Err(SkipReason::Corrupt("binary file with NUL bytes".into()));
        }
    }

    match std::str::from_utf8(body) {
        Ok(s) => Ok(s.to_owned()),
        Err(_) => {
            let (cow, _, _) = WINDOWS_1252.decode(body);
            Ok(cow.into_owned())
        }
    }
}

fn looks_like_utf16le(sample: &[u8]) -> bool {
    if sample.len() < 8 {
        return false;
    }
    let pairs = sample.len() / 2;
    let mut printable_le = 0usize;
    for chunk in sample.chunks_exact(2) {
        let lo = chunk[0];
        let hi = chunk[1];
        if hi == 0 && (lo.is_ascii_graphic() || lo.is_ascii_whitespace()) {
            printable_le += 1;
        }
    }
    printable_le * 100 >= pairs * 80
}

pub fn extract(path: &Path) -> Result<String, SkipReason> {
    let bytes = std::fs::read(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    decode_bytes(&bytes)
}

/// Strip script/style blocks and HTML tags cleanly into readable plain text.
pub fn strip_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() / 2);
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut in_skip = false;
    let mut skip_end: &[u8] = b"";

    while i < bytes.len() {
        if in_skip {
            if bytes[i] == b'<'
                && bytes[i..].len() >= skip_end.len()
                && bytes[i..i + skip_end.len()].eq_ignore_ascii_case(skip_end)
            {
                i += skip_end.len();
                in_skip = false;
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'<' {
            let rem = &bytes[i..];
            if rem.len() >= 7 && rem[..7].eq_ignore_ascii_case(b"<script") {
                in_skip = true;
                skip_end = b"</script>";
                i += 7;
                continue;
            }
            if rem.len() >= 6 && rem[..6].eq_ignore_ascii_case(b"<style") {
                in_skip = true;
                skip_end = b"</style>";
                i += 6;
                continue;
            }
            if let Some(rel_end) = memchr_gt(rem) {
                if !out.ends_with(' ') && !out.ends_with('\n') && !out.is_empty() {
                    out.push(' ');
                }
                i += rel_end + 1;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn memchr_gt(slice: &[u8]) -> Option<usize> {
    slice.iter().position(|&b| b == b'>')
}

pub fn extract_html(path: &Path) -> Result<String, SkipReason> {
    let raw = extract(path)?;
    Ok(strip_html(&raw))
}
