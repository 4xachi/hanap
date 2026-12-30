use super::{ExtractedDoc, SectionSpan, SkipReason};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const PDF_TIMEOUT_SECS: u64 = 8;

/// Extract PDF text per-page via `lopdf` (for page coordinates), falling back to `pdf-extract`.
/// Runs on a bounded timeout thread so a pathological PDF can never hang an indexing worker.
pub fn extract(path: &Path) -> Result<ExtractedDoc, SkipReason> {
    let bytes = std::fs::read(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(PDF_TIMEOUT_SECS);

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| extract_from_bytes(&bytes, deadline)));
        let mapped = match outcome {
            Ok(res) => res,
            Err(_) => Err(SkipReason::Corrupt("pdf parser panicked".into())),
        };
        let _ = tx.send(mapped);
    });

    match rx.recv_timeout(Duration::from_secs(PDF_TIMEOUT_SECS)) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(SkipReason::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(SkipReason::Corrupt("pdf extractor crashed".into()))
        }
    }
}

fn extract_from_bytes(bytes: &[u8], deadline: Instant) -> Result<ExtractedDoc, SkipReason> {
    if let Ok(doc) = lopdf::Document::load_mem(bytes) {
        if doc.is_encrypted() {
            return Err(SkipReason::Encrypted);
        }
        let mut page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
        page_nums.sort_unstable();

        let mut out = String::new();
        let mut sections = Vec::new();
        for pnum in page_nums {
            if Instant::now() >= deadline {
                break;
            }
            let Ok(text) = doc.extract_text(&[pnum]) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            let start = out.len();
            out.push_str(trimmed);
            let end = out.len();
            sections.push(SectionSpan {
                label: format!("p. {pnum}"),
                byte_start: start,
                byte_end: end,
            });
        }
        if !out.trim().is_empty() {
            return Ok(ExtractedDoc {
                body: out,
                sections,
                truncated: false,
            });
        }
    }

    if Instant::now() >= deadline {
        return Err(SkipReason::Timeout);
    }

    match pdf_extract::extract_text_from_mem(bytes) {
        Ok(text) => Ok(ExtractedDoc::plain(text, false)),
        Err(err) => {
            let msg = err.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("encrypt") || lower.contains("password") {
                Err(SkipReason::Encrypted)
            } else {
                Err(SkipReason::Corrupt(msg))
            }
        }
    }
}
