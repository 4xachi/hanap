use super::SkipReason;
use std::path::Path;

const BINARY_PROBE_BYTES: usize = 8192;

pub fn extract(path: &Path) -> Result<String, SkipReason> {
    let bytes = std::fs::read(path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    if probe_len > 0 {
        let nul_count = bytes[..probe_len].iter().filter(|&&b| b == 0).count();
        if nul_count * 100 > probe_len {
            return Err(SkipReason::Corrupt("binary file with NUL bytes".into()));
        }
    }

    let text = String::from_utf8_lossy(&bytes);
    let cleaned = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(cleaned.to_owned())
}
