use super::SkipReason;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

// shortcut: pdf-extract skips scanned PDFs and lacks per-file timeout, upgrade to pdfium/subprocess isolation if pathological PDFs hang.
pub fn extract(path: &Path) -> Result<String, SkipReason> {
    let bytes = std::fs::read(path).map_err(|e| SkipReason::IoError(e.to_string()))?;

    let result = catch_unwind(AssertUnwindSafe(|| pdf_extract::extract_text_from_mem(&bytes)));
    match result {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(err)) => {
            let msg = err.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("encrypt") || lower.contains("password") {
                Err(SkipReason::Encrypted)
            } else {
                Err(SkipReason::Corrupt(msg))
            }
        }
        Err(_) => Err(SkipReason::Corrupt("pdf-extract panicked".into())),
    }
}
