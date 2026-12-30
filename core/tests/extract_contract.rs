use hanap_core::extract::{extract_text, extract_text_with_limits, SkipReason};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn write_zip(path: &Path, entries: &[(&str, &str)]) {
    let file = File::create(path).unwrap();
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default();
    for (name, content) in entries {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

/// Build a valid minimal PDF 1.4 with accurate byte-offset xref table.
fn build_minimal_pdf(content_stream: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = vec![0usize];
    let objects = vec![
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n".to_string(),
        format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{content_stream}\nendstream\nendobj\n",
            content_stream.len()
        ),
        "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string(),
    ];

    for obj in &objects {
        offsets.push(buf.len());
        buf.extend_from_slice(obj.as_bytes());
    }

    let xref_pos = buf.len();
    buf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    buf.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets[1..] {
        buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    buf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    buf
}

fn write_minimal_xlsx(path: &Path) {
    write_zip(
        path,
        &[
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Invoices" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#,
            ),
            (
                "xl/sharedStrings.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">
  <si><t>Vendor</t></si>
  <si><t>Maharlika Supply</t></si>
</sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>4200</v></c></row>
    <row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2"><v>9850</v></c></row>
  </sheetData>
</worksheet>"#,
            ),
        ],
    );
}

#[test]
fn extracts_plain_text_formats_and_unicode() {
    let dir = tempdir().unwrap();
    let cases = [
        ("note.txt", "\u{feff}Kumusta mundo — force majeure clause"),
        ("readme.md", "# Thesis Draft\nFilipino café 中文"),
        ("data.csv", "name,city\nAna,Manila"),
        ("meta.json", r#"{"clause":"indemnity"}"#),
        ("app.log", "INFO started hanap worker"),
    ];

    for (name, content) in cases {
        let p = dir.path().join(name);
        fs::write(&p, content).unwrap();
        let text = extract_text(&p).unwrap();
        assert!(!text.starts_with('\u{feff}'), "BOM should be stripped for {name}");
        assert!(text.contains(content.trim_start_matches('\u{feff}')));
    }

    let bin = dir.path().join("binary.txt");
    fs::write(&bin, [0u8; 64]).unwrap();
    assert!(matches!(extract_text(&bin), Err(SkipReason::Corrupt(_))));
}

#[test]
fn extracts_docx_text_with_paragraph_breaks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("contract.docx");
    write_zip(
        &path,
        &[(
            "word/document.xml",
            r#"<w:document><w:body>
<w:p><w:r><w:t>Force</w:t></w:r><w:r><w:t> majeure</w:t></w:r></w:p>
<w:p><w:r><w:t>Section &amp; 4</w:t></w:r></w:p>
</w:body></w:document>"#,
        )],
    );

    let text = extract_text(&path).unwrap();
    assert!(text.contains("Force majeure"), "got: {text:?}");
    assert!(text.contains("Section & 4"), "got: {text:?}");
    let p1 = text.find("Force majeure").unwrap();
    let p2 = text.find("Section & 4").unwrap();
    assert!(p1 < p2);
}

#[test]
fn extracts_pptx_slides_in_numeric_order() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("deck.pptx");
    write_zip(
        &path,
        &[
            (
                "ppt/slides/slide10.xml",
                r#"<p:sld><a:p><a:r><a:t>TenthSlideToken</a:t></a:r></a:p></p:sld>"#,
            ),
            (
                "ppt/slides/slide2.xml",
                r#"<p:sld><a:p><a:r><a:t>SecondSlideToken</a:t></a:r></a:p></p:sld>"#,
            ),
        ],
    );

    let text = extract_text(&path).unwrap();
    let i2 = text.find("SecondSlideToken").expect("slide 2 missing");
    let i10 = text.find("TenthSlideToken").expect("slide 10 missing");
    assert!(i2 < i10, "expected slide2 before slide10, got: {text:?}");
}

#[test]
fn extracts_xlsx_sheet_names_and_cells() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ledger.xlsx");
    write_minimal_xlsx(&path);

    let text = extract_text(&path).unwrap();
    assert!(text.contains("Invoices"), "got: {text:?}");
    assert!(text.contains("Maharlika Supply"), "got: {text:?}");
    assert!(text.contains("9850"), "got: {text:?}");
}

#[test]
fn extracts_valid_pdf_and_classifies_blank_and_corrupt_pdfs() {
    let dir = tempdir().unwrap();

    let valid = dir.path().join("brief.pdf");
    fs::write(&valid, build_minimal_pdf("BT /F1 12 Tf 72 720 Td (Hello Hanap Contract) Tj ET")).unwrap();
    let text = extract_text(&valid).unwrap();
    assert!(text.contains("Hello Hanap Contract"), "got: {text:?}");

    let blank = dir.path().join("scanned.pdf");
    fs::write(&blank, build_minimal_pdf("BT ET")).unwrap();
    assert_eq!(extract_text(&blank), Err(SkipReason::NoText));

    let corrupt = dir.path().join("broken.pdf");
    fs::write(&corrupt, b"not really a pdf at all").unwrap();
    assert!(matches!(extract_text(&corrupt), Err(SkipReason::Corrupt(_))));
}

#[test]
fn handles_corrupt_docx_unsupported_oversized_and_utf8_cap() {
    let dir = tempdir().unwrap();

    let bad_docx = dir.path().join("bad.docx");
    fs::write(&bad_docx, b"not a zip").unwrap();
    assert!(matches!(extract_text(&bad_docx), Err(SkipReason::Corrupt(_))));

    let unsupported = dir.path().join("image.png");
    fs::write(&unsupported, b"png").unwrap();
    assert_eq!(extract_text(&unsupported), Err(SkipReason::Unsupported));

    let big = dir.path().join("huge.txt");
    fs::write(&big, "abcdefghij").unwrap();
    assert_eq!(
        extract_text_with_limits(&big, 5, 100),
        Err(SkipReason::Oversized)
    );

    let utf8 = dir.path().join("utf8.txt");
    fs::write(&utf8, "éééé").unwrap(); // 2 bytes per char
    let truncated = extract_text_with_limits(&utf8, 100, 5).unwrap();
    assert_eq!(truncated, "éé");
}
