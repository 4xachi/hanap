use crate::extract::plain::{decode_bytes, strip_html};
use crate::extract::{is_image_ext, normalize_ext};
use calamine::{open_workbook_auto, Data, Reader as CalamineReader};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;
use zip::ZipArchive;

const MAX_PREVIEW_HTML_BYTES: usize = 1_500_000;
const MAX_HTML_FILE_BYTES: usize = 512 * 1024;
const MAX_EMBED_IMAGE_BYTES: usize = 1024 * 1024;
const MAX_SHEETS: usize = 20;
const MAX_SHEET_ROWS: usize = 400;
const MAX_SHEET_COLS: usize = 40;
const PREVIEW_CACHE_CAP: usize = 48;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilePreview {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheets: Option<Vec<PreviewSheet>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slides: Option<Vec<PreviewSlide>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<PreviewEmail>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewSheet {
    pub name: String,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewSlideBlock {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub align: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub bold: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_pt: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewSlide {
    pub number: u32,
    pub title: String,
    pub blocks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub styled_blocks: Vec<PreviewSlideBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewEmail {
    pub from: String,
    pub to: String,
    pub date: String,
    pub subject: String,
    pub body: String,
}

impl FilePreview {
    fn simple(kind: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            html: None,
            sheets: None,
            slides: None,
            email: None,
            truncated: false,
        }
    }
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct CacheKey {
    path: PathBuf,
    mtime_ns: u128,
    size_bytes: u64,
}

struct PreviewCache {
    map: HashMap<CacheKey, FilePreview>,
    order: VecDeque<CacheKey>,
}

impl PreviewCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<FilePreview> {
        let hit = self.map.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(hit)
    }

    fn insert(&mut self, key: CacheKey, val: FilePreview) {
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        } else if self.order.len() >= PREVIEW_CACHE_CAP {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }
}

fn cache() -> &'static Mutex<PreviewCache> {
    static CACHE: OnceLock<Mutex<PreviewCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PreviewCache::new()))
}

fn cache_key_for(path: &Path) -> Option<CacheKey> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(CacheKey {
        path: path.to_path_buf(),
        mtime_ns,
        size_bytes: meta.len(),
    })
}

/// Produce a file-type-specific rich preview payload, backed by an in-memory 48-entry LRU cache.
pub fn render_file_preview(path: &Path) -> Result<FilePreview, String> {
    let key = cache_key_for(path);
    if let Some(ref k) = key {
        if let Ok(mut guard) = cache().lock() {
            if let Some(hit) = guard.get(k) {
                return Ok(hit);
            }
        }
    }

    let preview = render_file_preview_uncached(path)?;
    if let Some(k) = key {
        if let Ok(mut guard) = cache().lock() {
            guard.insert(k, preview.clone());
        }
    }
    Ok(preview)
}

fn render_file_preview_uncached(path: &Path) -> Result<FilePreview, String> {
    let ext = normalize_ext(path).unwrap_or_default();
    if ext == "pdf" {
        return Ok(FilePreview::simple("pdf"));
    }
    if is_image_ext(&ext) {
        return Ok(FilePreview::simple("image"));
    }
    match ext.as_str() {
        "docx" => render_docx_html(path),
        "xlsx" | "xls" | "xlsb" | "ods" => render_spreadsheet(path),
        "pptx" => render_pptx_slides(path),
        "odp" => render_odp_slides(path),
        "eml" => render_email(path),
        "html" | "htm" => render_raw_html(path),
        "md" => Ok(FilePreview::simple("markdown")),
        "csv" | "tsv" => Ok(FilePreview::simple("csv")),
        "json" | "xml" | "yaml" | "yml" | "toml" | "log" => Ok(FilePreview::simple("code")),
        _ => Ok(FilePreview::simple("text")),
    }
}

fn render_raw_html(path: &Path) -> Result<FilePreview, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    file.take(MAX_HTML_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    let truncated = buf.len() > MAX_HTML_FILE_BYTES;
    if truncated {
        buf.truncate(MAX_HTML_FILE_BYTES);
    }
    let html = decode_bytes(&buf).unwrap_or_else(|_| String::from_utf8_lossy(&buf).into_owned());
    Ok(FilePreview {
        kind: "html".into(),
        html: Some(html),
        sheets: None,
        slides: None,
        email: None,
        truncated,
    })
}

fn render_email(path: &Path) -> Result<FilePreview, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let raw = decode_bytes(&bytes).map_err(|e| e.detail())?;
    let (headers_part, body_part) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .unwrap_or((raw.as_str(), ""));

    let mut from = String::new();
    let mut to = String::new();
    let mut date = String::new();
    let mut subject = String::new();
    let mut is_html = false;
    let mut last_hdr: Option<&mut String> = None;

    for line in headers_part.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(ref mut h) = last_hdr {
                h.push(' ');
                h.push_str(line.trim());
            }
            continue;
        }
        last_hdr = None;
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "from" => {
                    from = val.to_owned();
                    last_hdr = Some(&mut from);
                }
                "to" => {
                    to = val.to_owned();
                    last_hdr = Some(&mut to);
                }
                "date" => {
                    date = val.to_owned();
                    last_hdr = Some(&mut date);
                }
                "subject" => {
                    subject = val.to_owned();
                    last_hdr = Some(&mut subject);
                }
                "content-type" if val.to_ascii_lowercase().contains("text/html") => {
                    is_html = true;
                }
                _ => {}
            }
        }
    }

    let body = if is_html || body_part.contains("<html") || body_part.contains("<body") {
        strip_html(body_part)
    } else {
        body_part.trim().to_owned()
    };

    Ok(FilePreview {
        kind: "email".into(),
        html: None,
        sheets: None,
        slides: None,
        email: Some(PreviewEmail {
            from,
            to,
            date,
            subject,
            body,
        }),
        truncated: false,
    })
}

fn format_cell(cell: &Data) -> String {
    match cell {
        Data::DateTime(dt) => format_excel_serial(dt.as_f64()),
        Data::DateTimeIso(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Convert Excel 1900 serial date float to ISO `YYYY-MM-DD` (plus `HH:MM` if fractional).
fn format_excel_serial(serial: f64) -> String {
    if !serial.is_finite() || serial < 0.0 || serial > 2_958_465.0 {
        return serial.to_string();
    }
    let whole = serial.floor() as i64;
    let frac = serial - whole as f64;
    // Excel 1900 leap-year bug: day 60 is fake 1900-02-29; offset from Unix epoch (1970-01-01 = 25569).
    let unix_days = if whole >= 60 { whole - 25569 } else { whole - 25568 };
    let (y, m, d) = civil_from_days(unix_days);
    if frac > 1e-6 {
        let total_secs = (frac * 86_400.0).round() as u32;
        let hh = (total_secs / 3600) % 24;
        let mm = (total_secs % 3600) / 60;
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02}")
    }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn render_spreadsheet(path: &Path) -> Result<FilePreview, String> {
    let mut wb = open_workbook_auto(path).map_err(|e| e.to_string())?;
    let names = wb.sheet_names();
    let mut sheets = Vec::new();
    let mut any_truncated = names.len() > MAX_SHEETS;

    for name in names.into_iter().take(MAX_SHEETS) {
        let Ok(range) = wb.worksheet_range(&name) else {
            continue;
        };
        let total_rows = range.height();
        let sheet_trunc = total_rows > MAX_SHEET_ROWS || range.width() > MAX_SHEET_COLS;
        if sheet_trunc {
            any_truncated = true;
        }
        let mut rows = Vec::new();
        for row in range.rows().take(MAX_SHEET_ROWS) {
            let cells: Vec<String> = row.iter().take(MAX_SHEET_COLS).map(format_cell).collect();
            rows.push(cells);
        }
        while rows.last().is_some_and(|r| r.iter().all(|c| c.trim().is_empty())) {
            rows.pop();
        }
        sheets.push(PreviewSheet {
            name,
            rows,
            total_rows,
            truncated: sheet_trunc,
        });
    }

    Ok(FilePreview {
        kind: "spreadsheet".into(),
        html: None,
        sheets: Some(sheets),
        slides: None,
        email: None,
        truncated: any_truncated,
    })
}

fn parse_numbered_xml(name: &str, prefix: &str) -> Option<u32> {
    name.strip_prefix(prefix)?.strip_suffix(".xml")?.parse::<u32>().ok()
}

fn parse_pptx_aspect_ratio(archive: &mut ZipArchive<File>) -> f32 {
    let Some(xml) = read_zip_string(archive, "ppt/presentation.xml", 512 * 1024) else {
        return 16.0 / 9.0;
    };
    let mut reader = Reader::from_str(&xml);
    loop {
        match reader.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref() == b"p:sldSz" => {
                let cx = attr_val(&e, b"cx").and_then(|s| s.parse::<f32>().ok());
                let cy = attr_val(&e, b"cy").and_then(|s| s.parse::<f32>().ok());
                if let (Some(w), Some(h)) = (cx, cy) {
                    if h > 0.0 {
                        return (w / h).clamp(1.0, 2.5);
                    }
                }
                break;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    16.0 / 9.0
}

fn render_pptx_slides(path: &Path) -> Result<FilePreview, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
    let aspect = parse_pptx_aspect_ratio(&mut archive);

    let mut slide_entries: Vec<(u32, String)> = Vec::new();
    let mut note_entries: HashMap<u32, String> = HashMap::new();
    for i in 0..archive.len() {
        let name = archive.by_index(i).map_err(|e| e.to_string())?.name().to_owned();
        if let Some(n) = parse_numbered_xml(&name, "ppt/slides/slide") {
            slide_entries.push((n, name));
        } else if let Some(n) = parse_numbered_xml(&name, "ppt/notesSlides/notesSlide") {
            note_entries.insert(n, name);
        }
    }
    slide_entries.sort_by_key(|(n, _)| *n);

    let mut slides = Vec::new();
    for (num, sname) in slide_entries.into_iter().take(120) {
        let (bg_color, styled_all) = read_zip_string(&mut archive, &sname, 4 * 1024 * 1024)
            .map(|xml| extract_pptx_slide_xml(&xml))
            .unwrap_or((None, Vec::new()));

        let paras: Vec<String> = styled_all.iter().map(|b| b.text.clone()).collect();
        let (title, blocks) = match paras.split_first() {
            Some((first, rest)) => (first.clone(), rest.to_vec()),
            None => (format!("Slide {num}"), Vec::new()),
        };
        let styled_blocks = if styled_all.len() > 1 {
            styled_all[1..].to_vec()
        } else {
            Vec::new()
        };
        let notes = note_entries.get(&num).and_then(|nn| {
            let np = read_zip_string(&mut archive, nn, 2 * 1024 * 1024)
                .map(|xml| extract_xml_paragraphs(&xml, b"a:t", b"a:p"))
                .unwrap_or_default();
            let joined = np.join("\n").trim().to_owned();
            if joined.is_empty() { None } else { Some(joined) }
        });
        slides.push(PreviewSlide {
            number: num,
            title,
            blocks,
            styled_blocks,
            bg_color,
            aspect_ratio: Some(aspect),
            notes,
        });
    }

    Ok(FilePreview {
        kind: "slides".into(),
        html: None,
        sheets: None,
        slides: Some(slides),
        email: None,
        truncated: false,
    })
}

fn extract_pptx_slide_xml(xml: &str) -> (Option<String>, Vec<PreviewSlideBlock>) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut bg_color: Option<String> = None;
    let mut in_bg = false;
    let mut in_para = false;
    let mut in_rpr = false;
    let mut in_text = false;
    let mut cur_text = String::new();
    let mut cur_align: Option<String> = None;
    let mut cur_color: Option<String> = None;
    let mut cur_bold = false;
    let mut cur_size: Option<f32> = None;
    let mut out = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"p:bg" => in_bg = true,
                b"a:srgbClr" if in_bg && bg_color.is_none() => {
                    bg_color = attr_val(&e, b"val").and_then(|v| sanitize_hex_color(&v));
                }
                b"a:srgbClr" if in_rpr && cur_color.is_none() => {
                    cur_color = attr_val(&e, b"val").and_then(|v| sanitize_hex_color(&v));
                }
                b"a:p" => {
                    in_para = true;
                    cur_text.clear();
                    cur_align = None;
                    cur_color = None;
                    cur_bold = false;
                    cur_size = None;
                }
                b"a:pPr" if in_para => {
                    cur_align = attr_val(&e, b"algn").and_then(|a| match a.as_str() {
                        "ctr" => Some("center".into()),
                        "r" => Some("right".into()),
                        "just" => Some("justify".into()),
                        _ => None,
                    });
                }
                b"a:rPr" if in_para => {
                    in_rpr = true;
                    if attr_val(&e, b"b").is_some_and(|v| v == "1" || v == "true") {
                        cur_bold = true;
                    }
                    if let Some(sz) = attr_val(&e, b"sz").and_then(|s| s.parse::<f32>().ok()) {
                        cur_size = Some((sz / 100.0).clamp(9.0, 48.0));
                    }
                }
                b"a:t" if in_para => in_text = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.name().as_ref() {
                b"a:srgbClr" if in_bg && bg_color.is_none() => {
                    bg_color = attr_val(&e, b"val").and_then(|v| sanitize_hex_color(&v));
                }
                b"a:srgbClr" if in_rpr && cur_color.is_none() => {
                    cur_color = attr_val(&e, b"val").and_then(|v| sanitize_hex_color(&v));
                }
                b"a:pPr" if in_para => {
                    cur_align = attr_val(&e, b"algn").and_then(|a| match a.as_str() {
                        "ctr" => Some("center".into()),
                        "r" => Some("right".into()),
                        "just" => Some("justify".into()),
                        _ => None,
                    });
                }
                b"a:rPr" if in_para => {
                    if attr_val(&e, b"b").is_some_and(|v| v == "1" || v == "true") {
                        cur_bold = true;
                    }
                    if let Some(sz) = attr_val(&e, b"sz").and_then(|s| s.parse::<f32>().ok()) {
                        cur_size = Some((sz / 100.0).clamp(9.0, 48.0));
                    }
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_text => {
                if let Ok(t) = e.unescape() {
                    cur_text.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"p:bg" => in_bg = false,
                b"a:rPr" => in_rpr = false,
                b"a:t" => in_text = false,
                b"a:p" => {
                    in_para = false;
                    let text = cur_text.trim().to_owned();
                    if !text.is_empty() {
                        out.push(PreviewSlideBlock {
                            text,
                            align: cur_align.take(),
                            color: cur_color.take(),
                            bold: cur_bold,
                            size_pt: cur_size.take(),
                        });
                    }
                    cur_text.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    (bg_color, out)
}

fn render_odp_slides(path: &Path) -> Result<FilePreview, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
    let xml = read_zip_string(&mut archive, "content.xml", 8 * 1024 * 1024)
        .ok_or_else(|| "missing content.xml".to_owned())?;
    let paras = extract_xml_paragraphs(&xml, b"text:p", b"text:p");
    let slide = PreviewSlide {
        number: 1,
        title: paras.first().cloned().unwrap_or_else(|| "Presentation".into()),
        blocks: paras.into_iter().skip(1).collect(),
        styled_blocks: Vec::new(),
        bg_color: None,
        aspect_ratio: Some(16.0 / 9.0),
        notes: None,
    };
    Ok(FilePreview {
        kind: "slides".into(),
        html: None,
        sheets: None,
        slides: Some(vec![slide]),
        email: None,
        truncated: false,
    })
}

fn extract_xml_paragraphs(xml: &str, text_tag: &[u8], para_tag: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == text_tag => in_text = true,
            Ok(Event::End(e)) => {
                if e.name().as_ref() == text_tag {
                    in_text = false;
                }
                if e.name().as_ref() == para_tag {
                    let t = cur.trim().to_owned();
                    if !t.is_empty() {
                        out.push(t);
                    }
                    cur.clear();
                }
            }
            Ok(Event::Text(e)) if in_text => {
                if let Ok(t) = e.unescape() {
                    cur.push_str(&t);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    let t = cur.trim().to_owned();
    if !t.is_empty() {
        out.push(t);
    }
    out
}

// ── DOCX Theme, Page Setup, Numbering & Rich HTML Renderer ───────────────────

#[derive(Debug, Default, Clone)]
struct DocxTheme {
    major_font: Option<String>,
    minor_font: Option<String>,
    colors: HashMap<String, String>,
}

impl DocxTheme {
    fn resolve_font(&self, theme_attr: &str) -> Option<String> {
        if theme_attr.starts_with("major") {
            self.major_font.clone()
        } else if theme_attr.starts_with("minor") {
            self.minor_font.clone()
        } else {
            None
        }
    }

    fn resolve_color(&self, name: &str) -> Option<String> {
        let mapped = match name {
            "text1" => "dk1",
            "background1" => "lt1",
            "text2" => "dk2",
            "background2" => "lt2",
            other => other,
        };
        self.colors.get(mapped).cloned()
    }
}

#[derive(Debug, Clone)]
struct PageSetup {
    width_pt: f32,
    height_pt: f32,
    top_pt: f32,
    right_pt: f32,
    bottom_pt: f32,
    left_pt: f32,
}

impl Default for PageSetup {
    fn default() -> Self {
        Self {
            width_pt: 612.0,
            height_pt: 792.0,
            top_pt: 54.0,
            right_pt: 54.0,
            bottom_pt: 54.0,
            left_pt: 54.0,
        }
    }
}

#[derive(Debug, Clone)]
struct NumberLevelDef {
    ordered: bool,
    bullet_text: String,
    left_pt: f32,
    hanging_pt: f32,
    color: Option<String>,
    font: Option<String>,
}

#[derive(Debug, Default, Clone)]
struct RunStyle {
    font: Option<String>,
    size_pt: Option<f32>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    color: Option<String>,
    bg: Option<String>,
    letter_spacing_pt: Option<f32>,
    caps: Option<bool>,
    small_caps: Option<bool>,
    vert: Option<String>,
}

impl RunStyle {
    fn merge_from(&mut self, child: &RunStyle) {
        if child.font.is_some() { self.font = child.font.clone(); }
        if child.size_pt.is_some() { self.size_pt = child.size_pt; }
        if child.bold.is_some() { self.bold = child.bold; }
        if child.italic.is_some() { self.italic = child.italic; }
        if child.underline.is_some() { self.underline = child.underline; }
        if child.strike.is_some() { self.strike = child.strike; }
        if child.color.is_some() { self.color = child.color.clone(); }
        if child.bg.is_some() { self.bg = child.bg.clone(); }
        if child.letter_spacing_pt.is_some() { self.letter_spacing_pt = child.letter_spacing_pt; }
        if child.caps.is_some() { self.caps = child.caps; }
        if child.small_caps.is_some() { self.small_caps = child.small_caps; }
        if child.vert.is_some() { self.vert = child.vert.clone(); }
    }

    fn to_css(&self) -> String {
        let mut s = String::new();
        if let Some(ref f) = self.font {
            let safe = sanitize_font_family(f);
            if !safe.is_empty() {
                s.push_str(&format!("font-family:'{safe}',Calibri,'Segoe UI',sans-serif;"));
            }
        }
        if let Some(pt) = self.size_pt {
            if (5.0..=96.0).contains(&pt) {
                s.push_str(&format!("font-size:{pt:.1}pt;"));
            }
        }
        if self.bold == Some(true) { s.push_str("font-weight:700;"); }
        else if self.bold == Some(false) { s.push_str("font-weight:400;"); }
        if self.italic == Some(true) { s.push_str("font-style:italic;"); }
        let mut deco = Vec::new();
        if self.underline == Some(true) { deco.push("underline"); }
        if self.strike == Some(true) { deco.push("line-through"); }
        if !deco.is_empty() {
            s.push_str(&format!("text-decoration:{};", deco.join(" ")));
        }
        if let Some(ref c) = self.color {
            s.push_str(&format!("color:{c};"));
        }
        if let Some(ref bg) = self.bg {
            s.push_str(&format!("background-color:{bg};"));
        }
        if let Some(ls) = self.letter_spacing_pt {
            if ls.abs() >= 0.05 && ls.abs() <= 12.0 {
                s.push_str(&format!("letter-spacing:{ls:.2}pt;"));
            }
        }
        if self.caps == Some(true) {
            s.push_str("text-transform:uppercase;");
        } else if self.small_caps == Some(true) {
            s.push_str("font-variant:small-caps;");
        }
        if let Some(ref v) = self.vert {
            if v == "superscript" { s.push_str("vertical-align:super;font-size:0.75em;"); }
            else if v == "subscript" { s.push_str("vertical-align:sub;font-size:0.75em;"); }
        }
        s
    }
}

#[derive(Debug, Default, Clone)]
struct ParaStyle {
    align: Option<String>,
    space_before_pt: Option<f32>,
    space_after_pt: Option<f32>,
    line_height_css: Option<String>,
    indent_left_pt: Option<f32>,
    border_bottom: Option<String>,
    border_top: Option<String>,
    shd_fill: Option<String>,
    has_right_tab: bool,
    num_id: Option<String>,
    num_level: u32,
}

impl ParaStyle {
    fn merge_from(&mut self, child: &ParaStyle) {
        if child.align.is_some() { self.align = child.align.clone(); }
        if child.space_before_pt.is_some() { self.space_before_pt = child.space_before_pt; }
        if child.space_after_pt.is_some() { self.space_after_pt = child.space_after_pt; }
        if child.line_height_css.is_some() { self.line_height_css = child.line_height_css.clone(); }
        if child.indent_left_pt.is_some() { self.indent_left_pt = child.indent_left_pt; }
        if child.border_bottom.is_some() { self.border_bottom = child.border_bottom.clone(); }
        if child.border_top.is_some() { self.border_top = child.border_top.clone(); }
        if child.shd_fill.is_some() { self.shd_fill = child.shd_fill.clone(); }
        if child.has_right_tab { self.has_right_tab = true; }
        if child.num_id.is_some() { self.num_id = child.num_id.clone(); }
        if child.num_level > 0 { self.num_level = child.num_level; }
    }

    fn to_css(&self, is_list_item: bool) -> String {
        let mut s = String::new();
        if let Some(ref a) = self.align {
            s.push_str(&format!("text-align:{a};"));
        }
        let mt = self.space_before_pt.unwrap_or(0.0).clamp(0.0, 72.0);
        let mb = self.space_after_pt.unwrap_or(3.0).clamp(0.0, 72.0);
        s.push_str(&format!("margin:{mt:.1}pt 0 {mb:.1}pt 0;"));
        if let Some(ref lh) = self.line_height_css {
            s.push_str(&format!("line-height:{lh};"));
        }
        if !is_list_item {
            if let Some(ind) = self.indent_left_pt {
                if ind > 0.0 {
                    s.push_str(&format!("padding-left:{:.1}pt;", ind.min(180.0)));
                }
            }
        }
        if let Some(ref b) = self.border_bottom {
            s.push_str(&format!("border-bottom:{b};padding-bottom:1.5pt;"));
        }
        if let Some(ref t) = self.border_top {
            s.push_str(&format!("border-top:{t};padding-top:1.5pt;"));
        }
        if let Some(ref bg) = self.shd_fill {
            s.push_str(&format!("background-color:{bg};padding:2pt 4pt;"));
        }
        s
    }
}

#[derive(Debug, Default, Clone)]
struct StyleDef {
    based_on: Option<String>,
    ppr: ParaStyle,
    rpr: RunStyle,
}

#[derive(Debug, Default)]
struct DocxStyles {
    default_ppr: ParaStyle,
    default_rpr: RunStyle,
    by_id: HashMap<String, StyleDef>,
    default_para_style_id: Option<String>,
}

impl DocxStyles {
    fn resolve_para(&self, style_id: Option<&str>) -> (ParaStyle, RunStyle) {
        let mut ppr = self.default_ppr.clone();
        let mut rpr = self.default_rpr.clone();
        let target = style_id.or(self.default_para_style_id.as_deref());
        let Some(start) = target else {
            return (ppr, rpr);
        };
        let mut chain = Vec::new();
        let mut cur = Some(start);
        for _ in 0..10 {
            let Some(id) = cur else { break };
            let Some(def) = self.by_id.get(id) else { break };
            chain.push(def);
            cur = def.based_on.as_deref();
        }
        for def in chain.into_iter().rev() {
            ppr.merge_from(&def.ppr);
            rpr.merge_from(&def.rpr);
        }
        (ppr, rpr)
    }

    fn resolve_run(&self, base_rpr: &RunStyle, style_id: Option<&str>) -> RunStyle {
        let mut rpr = base_rpr.clone();
        let Some(start) = style_id else {
            return rpr;
        };
        let mut chain = Vec::new();
        let mut cur = Some(start);
        for _ in 0..10 {
            let Some(id) = cur else { break };
            let Some(def) = self.by_id.get(id) else { break };
            chain.push(def);
            cur = def.based_on.as_deref();
        }
        for def in chain.into_iter().rev() {
            rpr.merge_from(&def.rpr);
        }
        rpr
    }
}

#[derive(Debug, Clone)]
enum RelTarget {
    External(String),
    Media(String),
}

fn render_docx_html(path: &Path) -> Result<FilePreview, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;

    let theme = read_zip_string(&mut archive, "word/theme/theme1.xml", 512 * 1024)
        .map(|s| parse_theme_xml(&s))
        .unwrap_or_default();
    let styles = read_zip_string(&mut archive, "word/styles.xml", 4 * 1024 * 1024)
        .map(|s| parse_styles_xml(&s, &theme))
        .unwrap_or_default();
    let rels = read_zip_string(&mut archive, "word/_rels/document.xml.rels", 2 * 1024 * 1024)
        .map(|s| parse_rels_xml(&s))
        .unwrap_or_default();
    let numbering = read_zip_string(&mut archive, "word/numbering.xml", 2 * 1024 * 1024)
        .map(|s| parse_numbering_xml(&s, &theme))
        .unwrap_or_default();

    let mut media_uris: HashMap<String, String> = HashMap::new();
    for (rid, target) in &rels {
        if let RelTarget::Media(rel_path) = target {
            let zip_path = if rel_path.starts_with('/') {
                rel_path.trim_start_matches('/').to_owned()
            } else if rel_path.starts_with("word/") {
                rel_path.clone()
            } else {
                format!("word/{rel_path}")
            };
            if let Some(mime) = image_mime_for_path(&zip_path) {
                if let Some(bytes) = read_zip_bytes(&mut archive, &zip_path, MAX_EMBED_IMAGE_BYTES) {
                    media_uris.insert(rid.clone(), format!("data:{mime};base64,{}", encode_base64(&bytes)));
                }
            }
        }
    }

    let doc_xml = read_zip_string(&mut archive, "word/document.xml", 12 * 1024 * 1024)
        .ok_or_else(|| "missing word/document.xml".to_owned())?;
    let page_setup = parse_sect_pr(&doc_xml);

    let mut list_counters: HashMap<String, u32> = HashMap::new();
    let mut header_html = String::new();
    if let Some(hxml) = read_zip_string(&mut archive, "word/header1.xml", 512 * 1024) {
        render_docx_body_xml(
            &hxml,
            &styles,
            &theme,
            &rels,
            &media_uris,
            &numbering,
            &mut list_counters,
            &mut header_html,
            64 * 1024,
        );
    }

    let mut body_html = String::with_capacity(8192);
    let truncated = render_docx_body_xml(
        &doc_xml,
        &styles,
        &theme,
        &rels,
        &media_uris,
        &numbering,
        &mut list_counters,
        &mut body_html,
        MAX_PREVIEW_HTML_BYTES,
    );

    let mut footer_html = String::new();
    if let Some(fxml) = read_zip_string(&mut archive, "word/footer1.xml", 512 * 1024) {
        render_docx_body_xml(
            &fxml,
            &styles,
            &theme,
            &rels,
            &media_uris,
            &numbering,
            &mut list_counters,
            &mut footer_html,
            64 * 1024,
        );
    }

    let mut sheet = String::with_capacity(body_html.len() + 256);
    sheet.push_str(&format!(
        "<div class=\"docx-sheet\" style=\"width:{:.1}pt;min-height:{:.1}pt;padding:{:.1}pt {:.1}pt {:.1}pt {:.1}pt;\">",
        page_setup.width_pt,
        page_setup.height_pt,
        page_setup.top_pt,
        page_setup.right_pt,
        page_setup.bottom_pt,
        page_setup.left_pt
    ));
    if !header_html.trim().is_empty() && !header_html.contains("docx-spacer") {
        sheet.push_str(&format!("<div class=\"docx-header\">{header_html}</div>"));
    }
    sheet.push_str(&body_html);
    if !footer_html.trim().is_empty() && !footer_html.contains("docx-spacer") {
        sheet.push_str(&format!("<div class=\"docx-footer\">{footer_html}</div>"));
    }
    sheet.push_str("</div>");

    Ok(FilePreview {
        kind: "docx".into(),
        html: Some(sheet),
        sheets: None,
        slides: None,
        email: None,
        truncated,
    })
}

fn parse_theme_xml(xml: &str) -> DocxTheme {
    let mut theme = DocxTheme::default();
    let mut reader = Reader::from_str(xml);
    let mut in_major = false;
    let mut in_minor = false;
    let mut cur_color_slot: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let n = e.name();
                match n.as_ref() {
                    b"a:majorFont" => in_major = true,
                    b"a:minorFont" => in_minor = true,
                    b"a:dk1" | b"a:lt1" | b"a:dk2" | b"a:lt2"
                    | b"a:accent1" | b"a:accent2" | b"a:accent3"
                    | b"a:accent4" | b"a:accent5" | b"a:accent6"
                    | b"a:hlink" | b"a:folHlink" => {
                        let name = std::str::from_utf8(n.as_ref()).unwrap_or("").trim_start_matches("a:");
                        cur_color_slot = Some(name.to_owned());
                    }
                    b"a:latin" if in_major && theme.major_font.is_none() => {
                        theme.major_font = attr_val(&e, b"typeface");
                    }
                    b"a:latin" if in_minor && theme.minor_font.is_none() => {
                        theme.minor_font = attr_val(&e, b"typeface");
                    }
                    b"a:srgbClr" => {
                        if let (Some(ref slot), Some(v)) = (&cur_color_slot, attr_val(&e, b"val")) {
                            if let Some(hex) = sanitize_hex_color(&v) {
                                theme.colors.insert(slot.clone(), hex);
                            }
                        }
                    }
                    b"a:sysClr" => {
                        if let (Some(ref slot), Some(v)) = (&cur_color_slot, attr_val(&e, b"lastClr")) {
                            if let Some(hex) = sanitize_hex_color(&v) {
                                theme.colors.entry(slot.clone()).or_insert(hex);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => match e.name().as_ref() {
                b"a:latin" if in_major && theme.major_font.is_none() => {
                    theme.major_font = attr_val(&e, b"typeface");
                }
                b"a:latin" if in_minor && theme.minor_font.is_none() => {
                    theme.minor_font = attr_val(&e, b"typeface");
                }
                b"a:srgbClr" => {
                    if let (Some(ref slot), Some(v)) = (&cur_color_slot, attr_val(&e, b"val")) {
                        if let Some(hex) = sanitize_hex_color(&v) {
                            theme.colors.insert(slot.clone(), hex);
                        }
                    }
                }
                b"a:sysClr" => {
                    if let (Some(ref slot), Some(v)) = (&cur_color_slot, attr_val(&e, b"lastClr")) {
                        if let Some(hex) = sanitize_hex_color(&v) {
                            theme.colors.entry(slot.clone()).or_insert(hex);
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => {
                let n = e.name();
                match n.as_ref() {
                    b"a:majorFont" => in_major = false,
                    b"a:minorFont" => in_minor = false,
                    b"a:dk1" | b"a:lt1" | b"a:dk2" | b"a:lt2"
                    | b"a:accent1" | b"a:accent2" | b"a:accent3"
                    | b"a:accent4" | b"a:accent5" | b"a:accent6"
                    | b"a:hlink" | b"a:folHlink" => cur_color_slot = None,
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    theme
}

fn parse_sect_pr(xml: &str) -> PageSetup {
    let mut ps = PageSetup::default();
    let Some(start) = xml.rfind("<w:sectPr") else {
        return ps;
    };
    let slice = &xml[start..];
    let mut reader = Reader::from_str(slice);
    loop {
        match reader.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) => match e.name().as_ref() {
                b"w:pgSz" => {
                    if let Some(w) = attr_val(&e, b"w:w").and_then(|s| s.parse::<f32>().ok()) {
                        ps.width_pt = (w / 20.0).clamp(320.0, 1200.0);
                    }
                    if let Some(h) = attr_val(&e, b"w:h").and_then(|s| s.parse::<f32>().ok()) {
                        ps.height_pt = (h / 20.0).clamp(400.0, 1800.0);
                    }
                }
                b"w:pgMar" => {
                    if let Some(v) = attr_val(&e, b"w:top").and_then(|s| s.parse::<f32>().ok()) {
                        ps.top_pt = (v / 20.0).clamp(0.0, 144.0);
                    }
                    if let Some(v) = attr_val(&e, b"w:right").and_then(|s| s.parse::<f32>().ok()) {
                        ps.right_pt = (v / 20.0).clamp(0.0, 144.0);
                    }
                    if let Some(v) = attr_val(&e, b"w:bottom").and_then(|s| s.parse::<f32>().ok()) {
                        ps.bottom_pt = (v / 20.0).clamp(0.0, 144.0);
                    }
                    if let Some(v) = attr_val(&e, b"w:left").and_then(|s| s.parse::<f32>().ok()) {
                        ps.left_pt = (v / 20.0).clamp(0.0, 144.0);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) if e.name().as_ref() == b"w:sectPr" => break,
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    ps
}

fn parse_rels_xml(xml: &str) -> HashMap<String, RelTarget> {
    let mut map = HashMap::new();
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref() == b"Relationship" => {
                let id = attr_val(&e, b"Id").unwrap_or_default();
                let target = attr_val(&e, b"Target").unwrap_or_default();
                let mode = attr_val(&e, b"TargetMode").unwrap_or_default();
                let rtype = attr_val(&e, b"Type").unwrap_or_default();
                if id.is_empty() || target.is_empty() {
                    continue;
                }
                if mode.eq_ignore_ascii_case("External") || rtype.ends_with("/hyperlink") {
                    if is_safe_url(&target) {
                        map.insert(id, RelTarget::External(target));
                    }
                } else if rtype.ends_with("/image") {
                    map.insert(id, RelTarget::Media(target));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    map
}

fn parse_numbering_xml(xml: &str, theme: &DocxTheme) -> HashMap<(String, u32), NumberLevelDef> {
    let mut abstract_levels: HashMap<(String, u32), NumberLevelDef> = HashMap::new();
    let mut num_to_abstract: HashMap<String, String> = HashMap::new();
    let mut reader = Reader::from_str(xml);

    let mut cur_abs: Option<String> = None;
    let mut cur_ilvl: Option<u32> = None;
    let mut cur_def = NumberLevelDef {
        ordered: false,
        bullet_text: "•".into(),
        left_pt: 18.0,
        hanging_pt: 12.0,
        color: None,
        font: None,
    };
    let mut cur_num: Option<String> = None;
    let mut in_rpr = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"w:abstractNum" => cur_abs = attr_val(&e, b"w:abstractNumId"),
                b"w:lvl" if cur_abs.is_some() => {
                    cur_ilvl = attr_val(&e, b"w:ilvl").and_then(|s| s.parse::<u32>().ok());
                    cur_def = NumberLevelDef {
                        ordered: false,
                        bullet_text: "•".into(),
                        left_pt: 18.0 + (cur_ilvl.unwrap_or(0) as f32 * 16.0),
                        hanging_pt: 12.0,
                        color: None,
                        font: None,
                    };
                }
                b"w:rPr" if cur_ilvl.is_some() => in_rpr = true,
                b"w:num" => cur_num = attr_val(&e, b"w:numId"),
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.name().as_ref() {
                b"w:numFmt" if cur_ilvl.is_some() => {
                    if let Some(fmt) = attr_val(&e, b"w:val") {
                        cur_def.ordered = matches!(
                            fmt.as_str(),
                            "decimal" | "lowerLetter" | "upperLetter" | "lowerRoman" | "upperRoman"
                        );
                    }
                }
                b"w:lvlText" if cur_ilvl.is_some() => {
                    if let Some(txt) = attr_val(&e, b"w:val") {
                        if !txt.trim().is_empty() {
                            cur_def.bullet_text = txt;
                        }
                    }
                }
                b"w:ind" if cur_ilvl.is_some() => {
                    if let Some(l) = attr_val(&e, b"w:left")
                        .or_else(|| attr_val(&e, b"w:start"))
                        .and_then(|s| s.parse::<f32>().ok())
                    {
                        cur_def.left_pt = (l / 20.0).clamp(0.0, 180.0);
                    }
                    if let Some(h) = attr_val(&e, b"w:hanging").and_then(|s| s.parse::<f32>().ok()) {
                        cur_def.hanging_pt = (h / 20.0).clamp(0.0, 48.0);
                    }
                }
                b"w:color" if in_rpr => {
                    if let Some(v) = attr_val(&e, b"w:val").and_then(|c| sanitize_hex_color(&c)) {
                        cur_def.color = Some(v);
                    } else if let Some(tc) = attr_val(&e, b"w:themeColor").and_then(|t| theme.resolve_color(&t)) {
                        cur_def.color = Some(tc);
                    }
                }
                b"w:rFonts" if in_rpr => {
                    cur_def.font = attr_val(&e, b"w:ascii")
                        .or_else(|| attr_val(&e, b"w:hAnsi"))
                        .or_else(|| attr_val(&e, b"w:asciiTheme").and_then(|t| theme.resolve_font(&t)));
                }
                b"w:abstractNumId" => {
                    if let (Some(ref num), Some(abs)) = (&cur_num, attr_val(&e, b"w:val")) {
                        num_to_abstract.insert(num.clone(), abs);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"w:rPr" => in_rpr = false,
                b"w:lvl" => {
                    if let (Some(ref abs), Some(lv)) = (&cur_abs, cur_ilvl.take()) {
                        abstract_levels.insert((abs.clone(), lv), cur_def.clone());
                    }
                }
                b"w:abstractNum" => cur_abs = None,
                b"w:num" => cur_num = None,
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    let mut out = HashMap::new();
    for (num, abs) in num_to_abstract {
        for ((a, lv), def) in &abstract_levels {
            if a == &abs {
                out.insert((num.clone(), *lv), def.clone());
            }
        }
    }
    out
}

fn parse_styles_xml(xml: &str, theme: &DocxTheme) -> DocxStyles {
    let mut styles = DocxStyles::default();
    let mut reader = Reader::from_str(xml);
    let mut in_doc_defaults = false;
    let mut skip_depth: usize = 0;
    let mut in_style: Option<(String, StyleDef)> = None;
    let mut in_ppr = false;
    let mut in_rpr = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let n = e.name();
                if skip_depth > 0 {
                    if matches!(n.as_ref(), b"w:latentStyles" | b"w:tblStylePr") {
                        skip_depth += 1;
                    }
                    continue;
                }
                match n.as_ref() {
                    b"w:latentStyles" | b"w:tblStylePr" => {
                        skip_depth = 1;
                    }
                    b"w:docDefaults" => in_doc_defaults = true,
                    b"w:style" => {
                        let stype = attr_val(&e, b"w:type").unwrap_or_default();
                        let sid = attr_val(&e, b"w:styleId").unwrap_or_default();
                        let is_def = attr_val(&e, b"w:default").is_some_and(|v| v == "1" || v == "true");
                        if is_def && stype == "paragraph" && styles.default_para_style_id.is_none() {
                            styles.default_para_style_id = Some(sid.clone());
                        }
                        in_style = Some((sid, StyleDef::default()));
                    }
                    b"w:pPr" => in_ppr = true,
                    b"w:rPr" => in_rpr = true,
                    b"w:basedOn" => {
                        if let Some((_, ref mut def)) = in_style {
                            def.based_on = attr_val(&e, b"w:val");
                        }
                    }
                    b"w:tab" if in_ppr => {
                        if attr_val(&e, b"w:val").as_deref() == Some("right") {
                            target_ppr(&mut styles, &mut in_style, in_doc_defaults).has_right_tab = true;
                        }
                    }
                    _ => {
                        if in_ppr {
                            apply_ppr_event(&e, target_ppr(&mut styles, &mut in_style, in_doc_defaults), theme);
                        } else if in_rpr {
                            apply_rpr_event(&e, target_rpr(&mut styles, &mut in_style, in_doc_defaults), theme);
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if skip_depth > 0 {
                    continue;
                }
                match e.name().as_ref() {
                    b"w:basedOn" => {
                        if let Some((_, ref mut def)) = in_style {
                            def.based_on = attr_val(&e, b"w:val");
                        }
                    }
                    b"w:tab" if in_ppr => {
                        if attr_val(&e, b"w:val").as_deref() == Some("right") {
                            target_ppr(&mut styles, &mut in_style, in_doc_defaults).has_right_tab = true;
                        }
                    }
                    _ => {
                        if in_ppr {
                            apply_ppr_event(&e, target_ppr(&mut styles, &mut in_style, in_doc_defaults), theme);
                        } else if in_rpr {
                            apply_rpr_event(&e, target_rpr(&mut styles, &mut in_style, in_doc_defaults), theme);
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let n = e.name();
                if skip_depth > 0 {
                    if matches!(n.as_ref(), b"w:latentStyles" | b"w:tblStylePr") {
                        skip_depth -= 1;
                    }
                    continue;
                }
                match n.as_ref() {
                    b"w:docDefaults" => in_doc_defaults = false,
                    b"w:pPr" => in_ppr = false,
                    b"w:rPr" => in_rpr = false,
                    b"w:style" => {
                        if let Some((sid, def)) = in_style.take() {
                            if !sid.is_empty() {
                                styles.by_id.insert(sid, def);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    styles
}

fn target_ppr<'a>(
    styles: &'a mut DocxStyles,
    in_style: &'a mut Option<(String, StyleDef)>,
    _in_defaults: bool,
) -> &'a mut ParaStyle {
    if let Some((_, ref mut def)) = in_style {
        &mut def.ppr
    } else {
        &mut styles.default_ppr
    }
}

fn target_rpr<'a>(
    styles: &'a mut DocxStyles,
    in_style: &'a mut Option<(String, StyleDef)>,
    _in_defaults: bool,
) -> &'a mut RunStyle {
    if let Some((_, ref mut def)) = in_style {
        &mut def.rpr
    } else {
        &mut styles.default_rpr
    }
}

fn apply_ppr_event(e: &BytesStart<'_>, ppr: &mut ParaStyle, theme: &DocxTheme) {
    match e.name().as_ref() {
        b"w:jc" => {
            if let Some(v) = attr_val(e, b"w:val") {
                ppr.align = match v.as_str() {
                    "center" => Some("center".into()),
                    "right" | "end" => Some("right".into()),
                    "both" | "distribute" => Some("justify".into()),
                    "left" | "start" => Some("left".into()),
                    _ => ppr.align.clone(),
                };
            }
        }
        b"w:spacing" => {
            if let Some(b) = attr_val(e, b"w:before").and_then(|s| s.parse::<f32>().ok()) {
                ppr.space_before_pt = Some(b / 20.0);
            }
            if let Some(a) = attr_val(e, b"w:after").and_then(|s| s.parse::<f32>().ok()) {
                ppr.space_after_pt = Some(a / 20.0);
            }
            if let Some(l) = attr_val(e, b"w:line").and_then(|s| s.parse::<f32>().ok()) {
                let rule = attr_val(e, b"w:lineRule").unwrap_or_else(|| "auto".into());
                if rule == "exact" || rule == "atLeast" {
                    let pt = (l / 20.0).clamp(8.0, 96.0);
                    ppr.line_height_css = Some(format!("{pt:.1}pt"));
                } else if rule == "auto" && l > 0.0 {
                    ppr.line_height_css = Some(format!("{:.2}", (l / 240.0).clamp(1.0, 2.5)));
                }
            }
        }
        b"w:ind" => {
            let left = attr_val(e, b"w:left")
                .or_else(|| attr_val(e, b"w:start"))
                .and_then(|s| s.parse::<f32>().ok());
            if let Some(tw) = left {
                ppr.indent_left_pt = Some(tw / 20.0);
            }
        }
        b"w:bottom" => {
            if let Some(bdr) = parse_border_css(e, theme) {
                ppr.border_bottom = Some(bdr);
            }
        }
        b"w:top" => {
            if let Some(bdr) = parse_border_css(e, theme) {
                ppr.border_top = Some(bdr);
            }
        }
        b"w:shd" => {
            if let Some(hex) = attr_val(e, b"w:fill").and_then(|v| sanitize_hex_color(&v)) {
                ppr.shd_fill = Some(hex);
            }
        }
        b"w:numId" => {
            if let Some(v) = attr_val(e, b"w:val") {
                if v != "0" {
                    ppr.num_id = Some(v);
                }
            }
        }
        b"w:ilvl" => {
            if let Some(v) = attr_val(e, b"w:val").and_then(|s| s.parse::<u32>().ok()) {
                ppr.num_level = v;
            }
        }
        _ => {}
    }
}

fn apply_rpr_event(e: &BytesStart<'_>, rpr: &mut RunStyle, theme: &DocxTheme) {
    match e.name().as_ref() {
        b"w:rFonts" => {
            let f = attr_val(e, b"w:ascii")
                .or_else(|| attr_val(e, b"w:hAnsi"))
                .or_else(|| attr_val(e, b"w:asciiTheme").and_then(|t| theme.resolve_font(&t)))
                .or_else(|| attr_val(e, b"w:hAnsiTheme").and_then(|t| theme.resolve_font(&t)));
            if f.is_some() {
                rpr.font = f;
            }
        }
        b"w:sz" => {
            if let Some(hp) = attr_val(e, b"w:val").and_then(|s| s.parse::<f32>().ok()) {
                rpr.size_pt = Some(hp / 2.0);
            }
        }
        b"w:spacing" => {
            if let Some(tw) = attr_val(e, b"w:val").and_then(|s| s.parse::<f32>().ok()) {
                rpr.letter_spacing_pt = Some(tw / 20.0);
            }
        }
        b"w:b" => rpr.bold = Some(toggle_val(e)),
        b"w:i" => rpr.italic = Some(toggle_val(e)),
        b"w:u" => {
            let val = attr_val(e, b"w:val").unwrap_or_else(|| "single".into());
            rpr.underline = Some(val != "none");
        }
        b"w:strike" => rpr.strike = Some(toggle_val(e)),
        b"w:caps" => rpr.caps = Some(toggle_val(e)),
        b"w:smallCaps" => rpr.small_caps = Some(toggle_val(e)),
        b"w:color" => {
            if let Some(hex) = attr_val(e, b"w:val").and_then(|v| sanitize_hex_color(&v)) {
                rpr.color = Some(hex);
            } else if let Some(tc) = attr_val(e, b"w:themeColor").and_then(|t| theme.resolve_color(&t)) {
                rpr.color = Some(tc);
            }
        }
        b"w:highlight" => {
            if let Some(val) = attr_val(e, b"w:val") {
                rpr.bg = highlight_color_hex(&val).map(str::to_owned);
            }
        }
        b"w:shd" => {
            if let Some(hex) = attr_val(e, b"w:fill").and_then(|v| sanitize_hex_color(&v)) {
                rpr.bg = Some(hex);
            }
        }
        b"w:vertAlign" => {
            rpr.vert = attr_val(e, b"w:val");
        }
        _ => {}
    }
}

fn toggle_val(e: &BytesStart<'_>) -> bool {
    match attr_val(e, b"w:val").as_deref() {
        Some("0") | Some("false") | Some("none") => false,
        _ => true,
    }
}

fn parse_border_css(e: &BytesStart<'_>, theme: &DocxTheme) -> Option<String> {
    let val = attr_val(e, b"w:val")?;
    if val == "none" || val == "nil" {
        return None;
    }
    let sz_eighths = attr_val(e, b"w:sz").and_then(|s| s.parse::<f32>().ok()).unwrap_or(6.0);
    let width_pt = (sz_eighths / 8.0).clamp(0.75, 4.0);
    let style = match val.as_str() {
        "dashed" | "dashSmallGap" => "dashed",
        "dotted" => "dotted",
        "double" => "double",
        _ => "solid",
    };
    let color = attr_val(e, b"w:color")
        .and_then(|c| sanitize_hex_color(&c))
        .or_else(|| attr_val(e, b"w:themeColor").and_then(|t| theme.resolve_color(&t)))
        .unwrap_or_else(|| "#cbd5e1".into());
    Some(format!("{width_pt:.2}pt {style} {color}"))
}

struct ActivePara {
    style_id: Option<String>,
    direct_ppr: ParaStyle,
    direct_rpr: RunStyle,
    left_html: String,
    right_html: String,
    split_at_tab: bool,
    has_content: bool,
}

impl ActivePara {
    fn new() -> Self {
        Self {
            style_id: None,
            direct_ppr: ParaStyle::default(),
            direct_rpr: RunStyle::default(),
            left_html: String::new(),
            right_html: String::new(),
            split_at_tab: false,
            has_content: false,
        }
    }

    fn target_buf(&mut self) -> &mut String {
        if self.split_at_tab {
            &mut self.right_html
        } else {
            &mut self.left_html
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_docx_body_xml(
    xml: &str,
    styles: &DocxStyles,
    theme: &DocxTheme,
    rels: &HashMap<String, RelTarget>,
    media_uris: &HashMap<String, String>,
    numbering: &HashMap<(String, u32), NumberLevelDef>,
    list_counters: &mut HashMap<String, u32>,
    out: &mut String,
    cap: usize,
) -> bool {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut truncated = false;
    let mut cur_para: Option<ActivePara> = None;
    let mut in_ppr = false;
    let mut in_rpr = false;
    let mut in_run = false;
    let mut in_text = false;
    let mut del_depth: usize = 0;
    let mut run_style_id: Option<String> = None;
    let mut run_rpr = RunStyle::default();
    let mut active_hyperlink: Option<String> = None;
    let mut tbl_has_grid = false;
    let mut in_tblpr = false;
    let mut tbl_buf = String::new();
    let mut in_table = false;
    let mut cur_cell_colspan: u32 = 1;
    let mut cur_cell_fill: Option<String> = None;
    let mut cur_cell_width_pt: Option<f32> = None;
    let mut cur_cell_valign: Option<&'static str> = None;
    let mut cur_cell_border: Option<String> = None;
    let mut in_tcpr = false;
    let mut in_tcborders = false;
    let mut cell_buf = String::new();
    let mut in_cell = false;

    loop {
        if out.len() >= cap {
            truncated = true;
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let n = e.name();
                if n.as_ref() == b"w:del" {
                    del_depth += 1;
                    continue;
                }
                if del_depth > 0 {
                    continue;
                }
                match n.as_ref() {
                    b"w:tbl" => {
                        in_table = true;
                        tbl_has_grid = false;
                        tbl_buf.clear();
                    }
                    b"w:tblPr" if in_table => in_tblpr = true,
                    b"w:tblStyle" if in_tblpr => {
                        if attr_val(&e, b"w:val").is_some_and(|v| v.to_ascii_lowercase().contains("grid")) {
                            tbl_has_grid = true;
                        }
                    }
                    b"w:tblBorders" if in_tblpr => tbl_has_grid = true,
                    b"w:tr" => tbl_buf.push_str("<tr>"),
                    b"w:tc" => {
                        in_cell = true;
                        cell_buf.clear();
                        cur_cell_colspan = 1;
                        cur_cell_fill = None;
                        cur_cell_width_pt = None;
                        cur_cell_valign = None;
                        cur_cell_border = None;
                    }
                    b"w:tcPr" => in_tcpr = true,
                    b"w:tcBorders" if in_tcpr => in_tcborders = true,
                    b"w:gridSpan" if in_tcpr => {
                        cur_cell_colspan = attr_val(&e, b"w:val")
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(1)
                            .clamp(1, 24);
                    }
                    b"w:shd" if in_tcpr => {
                        cur_cell_fill = attr_val(&e, b"w:fill").and_then(|v| sanitize_hex_color(&v));
                    }
                    b"w:tcW" if in_tcpr => {
                        if attr_val(&e, b"w:type").as_deref() == Some("dxa") {
                            if let Some(tw) = attr_val(&e, b"w:w").and_then(|s| s.parse::<f32>().ok()) {
                                cur_cell_width_pt = Some((tw / 20.0).clamp(12.0, 700.0));
                            }
                        }
                    }
                    b"w:vAlign" if in_tcpr => {
                        cur_cell_valign = match attr_val(&e, b"w:val").as_deref() {
                            Some("center") => Some("middle"),
                            Some("bottom") => Some("bottom"),
                            _ => Some("top"),
                        };
                    }
                    b"w:p" => {
                        cur_para = Some(ActivePara::new());
                    }
                    b"w:pPr" if cur_para.is_some() => in_ppr = true,
                    b"w:rPr" => in_rpr = true,
                    b"w:hyperlink" => {
                        if let Some(rid) = attr_val(&e, b"r:id") {
                            if let Some(RelTarget::External(url)) = rels.get(&rid) {
                                active_hyperlink = Some(url.clone());
                                if let Some(ref mut p) = cur_para {
                                    p.target_buf().push_str(&format!(
                                        "<a class=\"docx-link\" href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">",
                                        escape_attr(url)
                                    ));
                                }
                            }
                        }
                    }
                    b"w:r" => {
                        in_run = true;
                        run_style_id = None;
                        run_rpr = RunStyle::default();
                    }
                    b"w:t" if in_run => in_text = true,
                    b"w:pStyle" if in_ppr => {
                        if let Some(ref mut p) = cur_para {
                            p.style_id = attr_val(&e, b"w:val");
                        }
                    }
                    b"w:rStyle" if in_run && in_rpr => {
                        run_style_id = attr_val(&e, b"w:val");
                    }
                    b"w:tab" if in_ppr => {
                        if attr_val(&e, b"w:val").as_deref() == Some("right") {
                            if let Some(ref mut p) = cur_para {
                                p.direct_ppr.has_right_tab = true;
                            }
                        }
                    }
                    _ => {
                        if in_tcborders {
                            if let Some(bdr) = parse_border_css(&e, theme) {
                                let side = match n.as_ref() {
                                    b"w:top" => Some("border-top"),
                                    b"w:bottom" => Some("border-bottom"),
                                    b"w:left" => Some("border-left"),
                                    b"w:right" => Some("border-right"),
                                    _ => None,
                                };
                                if let Some(prop) = side {
                                    let entry = cur_cell_border.get_or_insert_with(String::new);
                                    entry.push_str(&format!("{prop}:{bdr};"));
                                }
                            }
                        } else if in_ppr && !in_rpr {
                            if let Some(ref mut p) = cur_para {
                                apply_ppr_event(&e, &mut p.direct_ppr, theme);
                            }
                        } else if in_rpr {
                            if in_run {
                                apply_rpr_event(&e, &mut run_rpr, theme);
                            } else if let Some(ref mut p) = cur_para {
                                apply_rpr_event(&e, &mut p.direct_rpr, theme);
                            }
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if del_depth > 0 {
                    continue;
                }
                let n = e.name();
                match n.as_ref() {
                    b"w:tblStyle" if in_tblpr => {
                        if attr_val(&e, b"w:val").is_some_and(|v| v.to_ascii_lowercase().contains("grid")) {
                            tbl_has_grid = true;
                        }
                    }
                    b"w:gridSpan" if in_tcpr => {
                        cur_cell_colspan = attr_val(&e, b"w:val")
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(1)
                            .clamp(1, 24);
                    }
                    b"w:shd" if in_tcpr => {
                        cur_cell_fill = attr_val(&e, b"w:fill").and_then(|v| sanitize_hex_color(&v));
                    }
                    b"w:tcW" if in_tcpr => {
                        if attr_val(&e, b"w:type").as_deref() == Some("dxa") {
                            if let Some(tw) = attr_val(&e, b"w:w").and_then(|s| s.parse::<f32>().ok()) {
                                cur_cell_width_pt = Some((tw / 20.0).clamp(12.0, 700.0));
                            }
                        }
                    }
                    b"w:vAlign" if in_tcpr => {
                        cur_cell_valign = match attr_val(&e, b"w:val").as_deref() {
                            Some("center") => Some("middle"),
                            Some("bottom") => Some("bottom"),
                            _ => Some("top"),
                        };
                    }
                    b"w:pStyle" if in_ppr => {
                        if let Some(ref mut p) = cur_para {
                            p.style_id = attr_val(&e, b"w:val");
                        }
                    }
                    b"w:rStyle" if in_run && in_rpr => {
                        run_style_id = attr_val(&e, b"w:val");
                    }
                    b"w:tab" => {
                        if in_ppr {
                            if attr_val(&e, b"w:val").as_deref() == Some("right") {
                                if let Some(ref mut p) = cur_para {
                                    p.direct_ppr.has_right_tab = true;
                                }
                            }
                        } else if in_run {
                            if let Some(ref mut p) = cur_para {
                                let (base_ppr, _) = styles.resolve_para(p.style_id.as_deref());
                                if (base_ppr.has_right_tab || p.direct_ppr.has_right_tab) && !p.split_at_tab {
                                    p.split_at_tab = true;
                                } else {
                                    p.target_buf().push_str("  ");
                                }
                            }
                        }
                    }
                    b"w:br" if in_run => {
                        if let Some(ref mut p) = cur_para {
                            if attr_val(&e, b"w:type").as_deref() == Some("page") {
                                p.target_buf().push_str("<hr class=\"docx-pagebreak\">");
                            } else {
                                p.target_buf().push_str("<br>");
                            }
                        }
                    }
                    b"a:blip" => {
                        if let Some(rid) = attr_val(&e, b"r:embed") {
                            if let Some(uri) = media_uris.get(&rid) {
                                if let Some(ref mut p) = cur_para {
                                    p.has_content = true;
                                    p.target_buf()
                                        .push_str(&format!("<img class=\"docx-img\" src=\"{uri}\" alt=\"\">"));
                                }
                            }
                        }
                    }
                    _ => {
                        if in_tcborders {
                            if let Some(bdr) = parse_border_css(&e, theme) {
                                let side = match n.as_ref() {
                                    b"w:top" => Some("border-top"),
                                    b"w:bottom" => Some("border-bottom"),
                                    b"w:left" => Some("border-left"),
                                    b"w:right" => Some("border-right"),
                                    _ => None,
                                };
                                if let Some(prop) = side {
                                    let entry = cur_cell_border.get_or_insert_with(String::new);
                                    entry.push_str(&format!("{prop}:{bdr};"));
                                }
                            }
                        } else if in_ppr && !in_rpr {
                            if let Some(ref mut p) = cur_para {
                                apply_ppr_event(&e, &mut p.direct_ppr, theme);
                            }
                        } else if in_rpr {
                            if in_run {
                                apply_rpr_event(&e, &mut run_rpr, theme);
                            } else if let Some(ref mut p) = cur_para {
                                apply_rpr_event(&e, &mut p.direct_rpr, theme);
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) if in_text && del_depth == 0 => {
                if let (Some(ref mut p), Ok(raw)) = (&mut cur_para, e.unescape()) {
                    if !raw.is_empty() {
                        p.has_content = true;
                        let (_, mut base_rpr) = styles.resolve_para(p.style_id.as_deref());
                        base_rpr.merge_from(&p.direct_rpr);
                        let mut eff_rpr = styles.resolve_run(&base_rpr, run_style_id.as_deref());
                        eff_rpr.merge_from(&run_rpr);
                        let css = eff_rpr.to_css();
                        let escaped = escape_html(&raw);
                        if css.is_empty() {
                            p.target_buf().push_str(&escaped);
                        } else {
                            p.target_buf()
                                .push_str(&format!("<span style=\"{css}\">{escaped}</span>"));
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let n = e.name();
                if n.as_ref() == b"w:del" {
                    del_depth = del_depth.saturating_sub(1);
                    continue;
                }
                if del_depth > 0 {
                    continue;
                }
                match n.as_ref() {
                    b"w:t" => in_text = false,
                    b"w:rPr" => in_rpr = false,
                    b"w:r" => {
                        in_run = false;
                        in_text = false;
                    }
                    b"w:pPr" => in_ppr = false,
                    b"w:tblPr" => in_tblpr = false,
                    b"w:tcBorders" => in_tcborders = false,
                    b"w:tcPr" => in_tcpr = false,
                    b"w:hyperlink" => {
                        if active_hyperlink.take().is_some() {
                            if let Some(ref mut p) = cur_para {
                                p.target_buf().push_str("</a>");
                            }
                        }
                    }
                    b"w:p" => {
                        if let Some(p) = cur_para.take() {
                            let rendered = finalize_para(p, styles, numbering, list_counters);
                            if in_cell {
                                cell_buf.push_str(&rendered);
                            } else if in_table {
                                tbl_buf.push_str(&rendered);
                            } else {
                                out.push_str(&rendered);
                            }
                        }
                    }
                    b"w:tc" => {
                        in_cell = false;
                        let mut attrs = String::new();
                        if cur_cell_colspan > 1 {
                            attrs.push_str(&format!(" colspan=\"{cur_cell_colspan}\""));
                        }
                        let mut style_str = String::new();
                        if let Some(ref fill) = cur_cell_fill {
                            style_str.push_str(&format!("background-color:{fill};"));
                        }
                        if let Some(wpt) = cur_cell_width_pt {
                            style_str.push_str(&format!("width:{wpt:.1}pt;"));
                        }
                        if let Some(va) = cur_cell_valign {
                            style_str.push_str(&format!("vertical-align:{va};"));
                        }
                        if let Some(ref bdr) = cur_cell_border {
                            style_str.push_str(bdr);
                        }
                        if !style_str.is_empty() {
                            attrs.push_str(&format!(" style=\"{style_str}\""));
                        }
                        tbl_buf.push_str(&format!("<td{attrs}>{cell_buf}</td>"));
                        cell_buf.clear();
                    }
                    b"w:tr" => tbl_buf.push_str("</tr>"),
                    b"w:tbl" => {
                        in_table = false;
                        let cls = if tbl_has_grid { "docx-table grid" } else { "docx-table" };
                        out.push_str(&format!("<table class=\"{cls}\">{tbl_buf}</table>"));
                        tbl_buf.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    truncated
}

fn finalize_para(
    p: ActivePara,
    styles: &DocxStyles,
    numbering: &HashMap<(String, u32), NumberLevelDef>,
    list_counters: &mut HashMap<String, u32>,
) -> String {
    let (mut ppr, _) = styles.resolve_para(p.style_id.as_deref());
    ppr.merge_from(&p.direct_ppr);
    let is_list = ppr.num_id.is_some();
    let css = ppr.to_css(is_list);

    if !p.has_content && p.left_html.is_empty() && p.right_html.is_empty() {
        return if ppr.border_bottom.is_some() {
            format!("<div style=\"{css}height:4pt;\"></div>")
        } else {
            "<p class=\"docx-spacer\"></p>".into()
        };
    }

    if p.split_at_tab {
        return format!(
            "<div class=\"docx-tab-row\" style=\"{css}\"><div class=\"docx-tab-left\">{}</div><div class=\"docx-tab-right\">{}</div></div>",
            p.left_html, p.right_html
        );
    }

    if let Some(ref nid) = ppr.num_id {
        let lvl = ppr.num_level;
        let def = numbering.get(&(nid.clone(), lvl));
        let (left_pt, hanging_pt, marker, marker_style) = if let Some(d) = def {
            let mk = if d.ordered {
                let key = format!("{nid}:{lvl}");
                let cnt = list_counters.entry(key).or_insert(0);
                *cnt += 1;
                format!("{cnt}.")
            } else {
                escape_html(&d.bullet_text)
            };
            let mut ms = String::new();
            if let Some(ref c) = d.color {
                ms.push_str(&format!("color:{c};"));
            }
            if let Some(ref f) = d.font {
                let safe = sanitize_font_family(f);
                if !safe.is_empty() {
                    ms.push_str(&format!("font-family:'{safe}',Calibri,sans-serif;"));
                }
            }
            (d.left_pt, d.hanging_pt, mk, ms)
        } else {
            (18.0 + (lvl as f32 * 16.0), 12.0, "•".into(), String::new())
        };
        let pad_left = (left_pt - hanging_pt).max(0.0);
        let min_w = hanging_pt.max(8.0);
        let style_attr = if marker_style.is_empty() {
            format!("min-width:{min_w:.1}pt;")
        } else {
            format!("min-width:{min_w:.1}pt;{marker_style}")
        };
        return format!(
            "<div class=\"docx-li\" style=\"{css}padding-left:{pad_left:.1}pt;\"><span class=\"docx-bullet\" style=\"{style_attr}\">{marker}</span><div class=\"docx-li-body\">{}</div></div>",
            p.left_html
        );
    }

    format!("<p style=\"{css}\">{}</p>", p.left_html)
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn attr_val(e: &BytesStart<'_>, target: &[u8]) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == target {
            return attr.unescape_value().ok().map(|c| c.into_owned());
        }
    }
    None
}

fn sanitize_hex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('#');
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("#{trimmed}"))
    } else {
        None
    }
}

fn sanitize_font_family(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-')
        .collect::<String>()
        .trim()
        .to_owned()
}

fn highlight_color_hex(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "yellow" => Some("#fef08a"),
        "green" => Some("#bbf7d0"),
        "cyan" => Some("#a5f3fc"),
        "magenta" => Some("#fbcfe8"),
        "blue" => Some("#bfdbfe"),
        "red" => Some("#fecaca"),
        "lightgray" => Some("#e5e7eb"),
        _ => None,
    }
}

fn is_safe_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_attr(raw: &str) -> String {
    escape_html(raw)
}

fn image_mime_for_path(path: &str) -> Option<&'static str> {
    let low = path.to_ascii_lowercase();
    if low.ends_with(".png") { Some("image/png") }
    else if low.ends_with(".jpg") || low.ends_with(".jpeg") { Some("image/jpeg") }
    else if low.ends_with(".gif") { Some("image/gif") }
    else if low.ends_with(".webp") { Some("image/webp") }
    else if low.ends_with(".bmp") { Some("image/bmp") }
    else { None }
}

fn read_zip_string(archive: &mut ZipArchive<File>, name: &str, max_bytes: usize) -> Option<String> {
    let entry = archive.by_name(name).ok()?;
    let mut s = String::new();
    entry.take(max_bytes as u64).read_to_string(&mut s).ok()?;
    Some(s)
}

fn read_zip_bytes(archive: &mut ZipArchive<File>, name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let entry = archive.by_name(name).ok()?;
    if entry.size() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::new();
    entry.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}
