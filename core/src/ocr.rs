use crate::extract::{ExtractedDoc, SectionSpan, SkipReason};
use std::path::Path;

/// Run zero-download OS-native OCR on a scanned PDF (page-by-page coordinates preserved).
pub fn ocr_pdf(path: &Path) -> Result<ExtractedDoc, SkipReason> {
    #[cfg(windows)]
    {
        win::ocr_pdf_winrt(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(SkipReason::NoText)
    }
}

/// Run zero-download OS-native OCR on a standalone image (PNG, JPG, BMP, WebP, TIFF).
pub fn ocr_image(path: &Path) -> Result<ExtractedDoc, SkipReason> {
    #[cfg(windows)]
    {
        win::ocr_image_winrt(path)
    }
    #[cfg(not(windows))]
    {
        fallback_tesseract(path)
    }
}

/// Dispatch OCR based on file extension.
pub fn ocr_file(path: &Path) -> Result<ExtractedDoc, SkipReason> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "pdf" {
        ocr_pdf(path)
    } else {
        ocr_image(path)
    }
}

#[cfg(not(windows))]
fn fallback_tesseract(path: &Path) -> Result<ExtractedDoc, SkipReason> {
    let output = std::process::Command::new("tesseract")
        .arg(path)
        .arg("stdout")
        .output()
        .map_err(|_| SkipReason::NoText)?;
    if !output.status.success() {
        return Err(SkipReason::NoText);
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        Err(SkipReason::NoText)
    } else {
        Ok(ExtractedDoc::plain(text, false))
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::core::HSTRING;
    use windows::Data::Pdf::PdfDocument;
    use windows::Graphics::Imaging::{BitmapDecoder, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::InMemoryRandomAccessStream;
    use windows::Storage::{FileAccessMode, StorageFile};

    fn create_engine() -> Result<OcrEngine, SkipReason> {
        OcrEngine::TryCreateFromUserProfileLanguages()
            .map_err(|e| SkipReason::Corrupt(format!("OS OCR engine unavailable: {e}")))
    }

    fn recognize_bitmap(engine: &OcrEngine, bitmap: &SoftwareBitmap) -> Result<String, SkipReason> {
        let res = engine
            .RecognizeAsync(bitmap)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?;
        let text = res
            .Text()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .to_string();
        Ok(text)
    }

    pub fn ocr_image_winrt(path: &Path) -> Result<ExtractedDoc, SkipReason> {
        let engine = create_engine()?;
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let cleaned = crate::paths::strip_verbatim_prefix(abs);
        let hpath = HSTRING::from(cleaned.to_string_lossy().as_ref());

        let file = StorageFile::GetFileFromPathAsync(&hpath)
            .map_err(|e| SkipReason::IoError(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        let stream = file
            .OpenAsync(FileAccessMode::Read)
            .map_err(|e| SkipReason::IoError(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        let decoder = BitmapDecoder::CreateAsync(&stream)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?;
        let bitmap = decoder
            .GetSoftwareBitmapAsync()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?;

        let text = recognize_bitmap(&engine, &bitmap)?;
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return Err(SkipReason::NoText);
        }
        Ok(ExtractedDoc::plain(trimmed, false))
    }

    pub fn ocr_pdf_winrt(path: &Path) -> Result<ExtractedDoc, SkipReason> {
        let engine = create_engine()?;
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let cleaned = crate::paths::strip_verbatim_prefix(abs);
        let hpath = HSTRING::from(cleaned.to_string_lossy().as_ref());

        let file = StorageFile::GetFileFromPathAsync(&hpath)
            .map_err(|e| SkipReason::IoError(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        let pdf = PdfDocument::LoadFromFileAsync(&file)
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .get()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?;

        let page_count = pdf
            .PageCount()
            .map_err(|e| SkipReason::Corrupt(e.to_string()))?
            .min(200); // Guard against pathological multi-thousand-page scans in Pass 2.

        let mut out = String::new();
        let mut sections = Vec::new();
        for i in 0..page_count {
            let Ok(page) = pdf.GetPage(i) else {
                continue;
            };
            let Ok(stream) = InMemoryRandomAccessStream::new() else {
                continue;
            };
            if page
                .RenderToStreamAsync(&stream)
                .and_then(|op| op.get())
                .is_err()
            {
                continue;
            }
            let Ok(decoder) = BitmapDecoder::CreateAsync(&stream).and_then(|op| op.get()) else {
                continue;
            };
            let Ok(bitmap) = decoder.GetSoftwareBitmapAsync().and_then(|op| op.get()) else {
                continue;
            };
            let Ok(raw_text) = recognize_bitmap(&engine, &bitmap) else {
                continue;
            };
            let trimmed = raw_text.trim();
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
                label: format!("p. {} (OCR)", i + 1),
                byte_start: start,
                byte_end: end,
            });
        }

        if out.trim().is_empty() {
            return Err(SkipReason::NoText);
        }
        Ok(ExtractedDoc {
            body: out,
            sections,
            truncated: false,
        })
    }
}
