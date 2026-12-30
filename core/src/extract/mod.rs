pub mod ooxml;
pub mod pdf;
pub mod plain;
pub mod xlsx;

use std::path::Path;

pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024; // 50 MB source file guard
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024; // 2 MB extracted text cap

pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "pdf", "docx", "pptx", "xlsx", "txt", "md", "csv", "json", "log",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Unsupported,
    Oversized,
    NoText,
    Encrypted,
    Corrupt(String),
    IoError(String),
}

impl SkipReason {
    pub fn as_code(&self) -> &'static str {
        match self {
            SkipReason::Unsupported => "unsupported",
            SkipReason::Oversized => "oversized",
            SkipReason::NoText => "no_text",
            SkipReason::Encrypted => "encrypted",
            SkipReason::Corrupt(_) => "corrupt",
            SkipReason::IoError(_) => "io_error",
        }
    }

    pub fn is_no_text(&self) -> bool {
        matches!(self, SkipReason::NoText)
    }

    /// Transient I/O failures (like locked files) should be retried on the next Sync.
    pub fn is_retryable(&self) -> bool {
        matches!(self, SkipReason::IoError(_))
    }
}

/// Normalize a file's extension to lowercase without a leading dot.
pub fn normalize_ext(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

pub fn is_supported_ext(ext: &str) -> bool {
    SUPPORTED_EXTENSIONS.contains(&ext)
}

/// Truncate `s` cleanly to at most `max_bytes` on a valid UTF-8 char boundary.
pub fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

/// Extract searchable plain UTF-8 text using production size limits.
pub fn extract_text(path: &Path) -> Result<String, SkipReason> {
    extract_text_with_limits(path, MAX_FILE_BYTES, MAX_BODY_BYTES)
}

/// Extract searchable plain UTF-8 text with explicit file/body byte limits (for tests).
pub fn extract_text_with_limits(
    path: &Path,
    max_file_bytes: u64,
    max_body_bytes: usize,
) -> Result<String, SkipReason> {
    let ext = normalize_ext(path).ok_or(SkipReason::Unsupported)?;
    if !is_supported_ext(&ext) {
        return Err(SkipReason::Unsupported);
    }

    let meta = std::fs::metadata(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    if meta.len() > max_file_bytes {
        return Err(SkipReason::Oversized);
    }

    let raw = match ext.as_str() {
        "txt" | "md" | "csv" | "json" | "log" => plain::extract(path)?,
        "docx" => ooxml::extract_docx(path, max_body_bytes)?,
        "pptx" => ooxml::extract_pptx(path, max_body_bytes)?,
        "xlsx" => xlsx::extract(path, max_body_bytes)?,
        "pdf" => pdf::extract(path)?,
        _ => return Err(SkipReason::Unsupported),
    };

    let capped = truncate_utf8(raw, max_body_bytes);
    if capped.trim().is_empty() {
        return Err(SkipReason::NoText);
    }
    Ok(capped)
}
