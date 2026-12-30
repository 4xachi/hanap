use super::SkipReason;
use std::path::Path;

/// Lightweight RTF plain-text extractor (strips control words, skips metadata destinations).
pub fn extract(path: &Path) -> Result<String, SkipReason> {
    let raw = std::fs::read_to_string(path)
        .or_else(|_| std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()))
        .map_err(|e| SkipReason::IoError(e.to_string()))?;

    if !raw.trim_start().starts_with(r"{\rtf") {
        return Err(SkipReason::Corrupt("missing {\\rtf header".into()));
    }

    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len() / 2);
    let mut i = 0usize;
    let mut skip_depth: Option<usize> = None;
    let mut depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            if skip_depth == Some(depth) {
                skip_depth = None;
            }
            depth = depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if skip_depth.is_some() {
            i += 1;
            continue;
        }
        if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'\\' | b'{' | b'}' => {
                    out.push(bytes[i] as char);
                    i += 1;
                }
                b'\'' if i + 2 < bytes.len() => {
                    if let Ok(val) = u8::from_str_radix(
                        std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""),
                        16,
                    ) {
                        out.push(val as char);
                    }
                    i += 3;
                }
                b'*' => {
                    skip_depth = Some(depth);
                    i += 1;
                }
                b'\n' | b'\r' => {
                    out.push('\n');
                    i += 1;
                }
                _ => {
                    let start = i;
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let word = &raw[start..i];
                    if i < bytes.len() && (bytes[i] == b'-' || bytes[i].is_ascii_digit()) {
                        if bytes[i] == b'-' {
                            i += 1;
                        }
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    if i < bytes.len() && bytes[i] == b' ' {
                        i += 1;
                    }
                    match word {
                        "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "header"
                        | "footer" => {
                            skip_depth = Some(depth);
                        }
                        "par" | "line" => out.push('\n'),
                        "tab" => out.push('\t'),
                        _ => {}
                    }
                }
            }
            continue;
        }
        if b == b'\r' || b == b'\n' {
            i += 1;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    Ok(out)
}
