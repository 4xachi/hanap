pub mod eml;
pub mod ooxml;
pub mod pdf;
pub mod plain;
pub mod rtf;
pub mod xlsx;

use serde::{Deserialize, Serialize};
use std::path::Path;

pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024; // 50 MB source file guard
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024; // 2 MB extracted text cap

/// Text/document extensions extracted in Pass 1.
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "pdf", "docx", "pptx", "xlsx", "xls", "xlsb", "ods", "odt", "odp", "rtf", "epub", "eml",
    "txt", "md", "csv", "tsv", "json", "log", "html", "htm", "xml", "yaml", "yml", "toml",
];

/// Image extensions eligible for Pass 2 OS-native OCR.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionSpan {
    pub label: String,
    pub byte_start: usize,
    pub byte_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDoc {
    pub body: String,
    pub sections: Vec<SectionSpan>,
    pub truncated: bool,
}

impl ExtractedDoc {
    pub fn plain(body: String, truncated: bool) -> Self {
        Self {
            body,
            sections: Vec::new(),
            truncated,
        }
    }

    /// Find the section label covering `byte_offset` in O(log n).
    pub fn section_at<'a>(sections: &'a [SectionSpan], byte_offset: usize) -> Option<&'a str> {
        if sections.is_empty() {
            return None;
        }
        let idx = sections.partition_point(|s| s.byte_end <= byte_offset);
        sections
            .get(idx)
            .filter(|s| byte_offset >= s.byte_start && byte_offset <= s.byte_end)
            .map(|s| s.label.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Unsupported,
    Oversized,
    NoText,
    Encrypted,
    Timeout,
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
            SkipReason::Timeout => "timeout",
            SkipReason::Corrupt(_) => "corrupt",
            SkipReason::IoError(_) => "io_error",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            SkipReason::Unsupported => "unsupported format".into(),
            SkipReason::Oversized => "exceeds 50 MB size limit".into(),
            SkipReason::NoText => "no extractable text (scanned or empty)".into(),
            SkipReason::Encrypted => "password-protected or encrypted".into(),
            SkipReason::Timeout => "extraction timed out".into(),
            SkipReason::Corrupt(msg) => format!("corrupt: {msg}"),
            SkipReason::IoError(msg) => format!("io error: {msg}"),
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

pub fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext)
}

/// Truncate `s` cleanly to at most `max_bytes` on a valid UTF-8 char boundary.
/// Returns `(truncated_string, was_truncated)`.
pub fn truncate_utf8_flag(mut s: String, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    (s, true)
}

pub fn truncate_utf8(s: String, max_bytes: usize) -> String {
    truncate_utf8_flag(s, max_bytes).0
}

fn clamp_sections(sections: Vec<SectionSpan>, max_len: usize) -> Vec<SectionSpan> {
    sections
        .into_iter()
        .filter(|s| s.byte_start < max_len)
        .map(|mut s| {
            s.byte_end = s.byte_end.min(max_len);
            s
        })
        .collect()
}

/// Extract searchable plain UTF-8 text (legacy compatibility wrapper).
pub fn extract_text(path: &Path) -> Result<String, SkipReason> {
    extract_document(path).map(|doc| doc.body)
}

/// Extract searchable plain UTF-8 text with explicit limits (compatibility wrapper for tests).
pub fn extract_text_with_limits(
    path: &Path,
    max_file_bytes: u64,
    max_body_bytes: usize,
) -> Result<String, SkipReason> {
    extract_document_with_limits(path, max_file_bytes, max_body_bytes).map(|doc| doc.body)
}

/// Extract document text plus structural page/sheet/slide coordinates using production limits.
pub fn extract_document(path: &Path) -> Result<ExtractedDoc, SkipReason> {
    extract_document_with_limits(path, MAX_FILE_BYTES, MAX_BODY_BYTES)
}

/// Extract document text plus structural coordinates with explicit limits.
pub fn extract_document_with_limits(
    path: &Path,
    max_file_bytes: u64,
    max_body_bytes: usize,
) -> Result<ExtractedDoc, SkipReason> {
    let ext = normalize_ext(path).ok_or(SkipReason::Unsupported)?;
    if !is_supported_ext(&ext) {
        return Err(SkipReason::Unsupported);
    }

    let meta = std::fs::metadata(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    if meta.len() > max_file_bytes {
        return Err(SkipReason::Oversized);
    }

    let mut doc = match ext.as_str() {
        "txt" | "md" | "csv" | "tsv" | "json" | "log" | "xml" | "yaml" | "yml" | "toml" => {
            ExtractedDoc::plain(plain::extract(path)?, false)
        }
        "html" | "htm" => ExtractedDoc::plain(plain::extract_html(path)?, false),
        "docx" => ooxml::extract_docx(path, max_body_bytes)?,
        "pptx" => ooxml::extract_pptx(path, max_body_bytes)?,
        "odt" | "odp" => ooxml::extract_odf_text(path, max_body_bytes)?,
        "epub" => ooxml::extract_epub(path, max_body_bytes)?,
        "xlsx" | "xls" | "xlsb" | "ods" => xlsx::extract(path, max_body_bytes)?,
        "rtf" => ExtractedDoc::plain(rtf::extract(path)?, false),
        "eml" => ExtractedDoc::plain(eml::extract(path)?, false),
        "pdf" => pdf::extract(path)?,
        _ => return Err(SkipReason::Unsupported),
    };

    let (body, was_truncated) = truncate_utf8_flag(doc.body, max_body_bytes);
    doc.truncated = doc.truncated || was_truncated;
    doc.sections = clamp_sections(doc.sections, body.len());
    doc.body = body;

    if doc.body.trim().is_empty() {
        return Err(SkipReason::NoText);
    }
    Ok(doc)
}
