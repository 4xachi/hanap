use super::{ExtractedDoc, SectionSpan, SkipReason};
use calamine::{open_workbook_auto, Reader};
use std::path::Path;

pub fn extract(path: &Path, max_body_bytes: usize) -> Result<ExtractedDoc, SkipReason> {
    let mut workbook = open_workbook_auto(path).map_err(|e| {
        let msg = e.to_string();
        let lower = msg.to_ascii_lowercase();
        if lower.contains("encrypt") || lower.contains("password") {
            SkipReason::Encrypted
        } else {
            SkipReason::Corrupt(msg)
        }
    })?;

    let sheets = workbook.sheet_names();
    let mut out = String::new();
    let mut sections = Vec::new();

    for sheet in sheets {
        if out.len() >= max_body_bytes {
            break;
        }
        let Ok(range) = workbook.worksheet_range(&sheet) else {
            continue;
        };
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let start = out.len();
        out.push_str(&sheet);
        out.push('\n');

        for row in range.rows() {
            if out.len() >= max_body_bytes {
                break;
            }
            let mut row_has_value = false;
            for cell in row {
                let s = cell.to_string();
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if row_has_value {
                    out.push('\t');
                }
                out.push_str(trimmed);
                row_has_value = true;
                if out.len() >= max_body_bytes {
                    break;
                }
            }
            if row_has_value {
                out.push('\n');
            }
        }
        let end = out.len();
        if end > start {
            sections.push(SectionSpan {
                label: format!("Sheet \"{sheet}\""),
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
