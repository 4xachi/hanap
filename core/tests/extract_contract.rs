use hanap_core::extract::{
    extract_document, extract_text, extract_text_with_limits, ExtractedDoc, SkipReason,
};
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

/// Build a valid minimal PDF 1.4 with one or more text pages and accurate byte-offset xref table.
fn build_minimal_pdf(pages: &[&str]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"%PDF-1.4\n");

    let mut objects: Vec<String> = Vec::new();
    // 1: Catalog, 2: Pages, 3: Font, then (Page, Content) pairs starting at 4.
    let mut kids = Vec::new();
    for i in 0..pages.len() {
        kids.push(format!("{} 0 R", 4 + i * 2));
    }
    objects.push("1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string());
    objects.push(format!(
        "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
        kids.join(" "),
        pages.len()
    ));
    objects.push("3 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string());

    for (i, stream) in pages.iter().enumerate() {
        let page_id = 4 + i * 2;
        let content_id = page_id + 1;
        objects.push(format!(
            "{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_id} 0 R /Resources << /Font << /F1 3 0 R >> >> >>\nendobj\n"
        ));
        objects.push(format!(
            "{content_id} 0 obj\n<< /Length {} >>\nstream\n{stream}\nendstream\nendobj\n",
            stream.len()
        ));
    }

    let mut offsets = vec![0usize];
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
fn extracts_plain_text_formats_utf16_and_unicode() {
    let dir = tempdir().unwrap();
    let cases = [
        ("note.txt", "\u{feff}Kumusta mundo — force majeure clause"),
        ("readme.md", "# Thesis Draft\nFilipino café 中文"),
        ("data.csv", "name,city\nAna,Manila"),
        ("meta.json", r#"{"clause":"indemnity"}"#),
        ("app.log", "INFO started hanap worker"),
        ("page.html", "<html><style>.x{color:red}</style><script>alert(1)</script><body><h1>Contract Header</h1><p>Arbitration &amp; notice</p></body></html>"),
    ];

    for (name, content) in cases {
        let p = dir.path().join(name);
        fs::write(&p, content).unwrap();
        let text = extract_text(&p).unwrap();
        assert!(!text.starts_with('\u{feff}'), "BOM should be stripped for {name}");
        if name == "page.html" {
            assert!(text.contains("Contract Header") && text.contains("Arbitration & notice"));
            assert!(!text.contains("alert(1)") && !text.contains("color:red"));
        } else {
            assert!(text.contains(content.trim_start_matches('\u{feff}')));
        }
    }

    // UTF-16LE with BOM (common Windows log/CSV export) must NOT be rejected as binary.
    let utf16_path = dir.path().join("winlog.txt");
    let mut bytes = vec![0xFFu8, 0xFE];
    for ch in "UTF16 invoice 1042".encode_utf16() {
        bytes.extend_from_slice(&ch.to_le_bytes());
    }
    fs::write(&utf16_path, bytes).unwrap();
    assert!(extract_text(&utf16_path).unwrap().contains("UTF16 invoice 1042"));

    // Genuine NUL-filled binary must still be rejected as corrupt.
    let bin = dir.path().join("binary.txt");
    fs::write(&bin, [0u8; 64]).unwrap();
    assert!(matches!(extract_text(&bin), Err(SkipReason::Corrupt(_))));
}

#[test]
fn extracts_docx_full_xml_tables_headers_footnotes_and_comments() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("contract.docx");
    write_zip(
        &path,
        &[
            (
                "word/document.xml",
                r#"<w:document><w:body>
<w:p><w:r><w:t>Force</w:t></w:r><w:r><w:t> majeure</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>ItemAlpha</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>AmountBeta</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:t>Section &amp; 4</w:t></w:r></w:p>
</w:body></w:document>"#,
            ),
            (
                "word/header1.xml",
                r#"<w:hdr><w:p><w:r><w:t>ConfidentialHeaderToken</w:t></w:r></w:p></w:hdr>"#,
            ),
            (
                "word/footnotes.xml",
                r#"<w:footnotes><w:footnote><w:p><w:r><w:t>FootnoteClauseToken</w:t></w:r></w:p></w:footnote></w:footnotes>"#,
            ),
            (
                "word/comments.xml",
                r#"<w:comments><w:comment><w:p><w:r><w:t>CounselCommentToken</w:t></w:r></w:p></w:comment></w:comments>"#,
            ),
        ],
    );

    let doc = extract_document(&path).unwrap();
    assert!(doc.body.contains("Force majeure"));
    assert!(doc.body.contains("ItemAlpha\tAmountBeta") || doc.body.contains("ItemAlpha\nAmountBeta"), "table cells must not glue: {:?}", doc.body);
    assert!(doc.body.contains("Section & 4"));
    assert!(doc.body.contains("ConfidentialHeaderToken"));
    assert!(doc.body.contains("FootnoteClauseToken"));
    assert!(doc.body.contains("CounselCommentToken"));

    let pos_fn = doc.body.find("FootnoteClauseToken").unwrap();
    assert_eq!(ExtractedDoc::section_at(&doc.sections, pos_fn), Some("Footnotes"));
}

#[test]
fn extracts_pptx_slides_and_speaker_notes_in_numeric_order() {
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
            (
                "ppt/notesSlides/notesSlide2.xml",
                r#"<p:notes><a:p><a:r><a:t>SpeakerNoteToken</a:t></a:r></a:p></p:notes>"#,
            ),
        ],
    );

    let doc = extract_document(&path).unwrap();
    let i2 = doc.body.find("SecondSlideToken").expect("slide 2 missing");
    let inote = doc.body.find("SpeakerNoteToken").expect("note missing");
    let i10 = doc.body.find("TenthSlideToken").expect("slide 10 missing");
    assert!(i2 < inote && inote < i10);
    assert_eq!(ExtractedDoc::section_at(&doc.sections, i2), Some("Slide 2"));
    assert_eq!(ExtractedDoc::section_at(&doc.sections, inote), Some("Slide 2 · Notes"));
    assert_eq!(ExtractedDoc::section_at(&doc.sections, i10), Some("Slide 10"));
}

#[test]
fn extracts_xlsx_with_sheet_coordinate_sections() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ledger.xlsx");
    write_minimal_xlsx(&path);

    let doc = extract_document(&path).unwrap();
    assert!(doc.body.contains("Invoices"));
    let pos = doc.body.find("Maharlika Supply").unwrap();
    assert_eq!(ExtractedDoc::section_at(&doc.sections, pos), Some("Sheet \"Invoices\""));
    assert!(doc.body.contains("9850"));
}

#[test]
fn extracts_rtf_eml_odt_and_epub() {
    let dir = tempdir().unwrap();

    let rtf = dir.path().join("memo.rtf");
    fs::write(&rtf, r#"{\rtf1\ansi{\fonttbl{\f0 Arial;}}Hello \b Hanap\b0  RTF\par Next line}"#).unwrap();
    let rt = extract_text(&rtf).unwrap();
    assert!(rt.contains("Hello Hanap RTF") && rt.contains("Next line"), "got: {rt:?}");
    assert!(!rt.contains("Arial"));

    let eml = dir.path().join("mail.eml");
    fs::write(&eml, "From: counsel@example.com\nSubject: Renewal Notice\n\nPlease review indemnity.").unwrap();
    let em = extract_text(&eml).unwrap();
    assert!(em.contains("Renewal Notice") && em.contains("indemnity"));

    let odt = dir.path().join("notes.odt");
    write_zip(&odt, &[("content.xml", r#"<doc><text:p>OpenDocumentClause</text:p></doc>"#)]);
    assert!(extract_text(&odt).unwrap().contains("OpenDocumentClause"));

    let epub = dir.path().join("book.epub");
    write_zip(&epub, &[("OEBPS/ch1.xhtml", "<html><body><p>EpubChapterToken</p></body></html>")]);
    let ep = extract_document(&epub).unwrap();
    assert!(ep.body.contains("EpubChapterToken"));
    assert_eq!(ExtractedDoc::section_at(&ep.sections, 0), Some("Ch. 1"));
}

#[test]
fn extracts_multipage_pdf_coordinates_and_classifies_blank_and_corrupt() {
    let dir = tempdir().unwrap();

    let multi = dir.path().join("brief.pdf");
    fs::write(
        &multi,
        build_minimal_pdf(&[
            "BT /F1 12 Tf 72 720 Td (PageOneIntro) Tj ET",
            "BT /F1 12 Tf 72 720 Td (PageTwoForceMajeure) Tj ET",
        ]),
    )
    .unwrap();
    let doc = extract_document(&multi).unwrap();
    let p2 = doc.body.find("PageTwoForceMajeure").expect("page 2 missing");
    assert_eq!(ExtractedDoc::section_at(&doc.sections, p2), Some("p. 2"));

    let blank = dir.path().join("scanned.pdf");
    fs::write(&blank, build_minimal_pdf(&["BT ET"])).unwrap();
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

    let unsupported = dir.path().join("archive.zip");
    fs::write(&unsupported, b"pk").unwrap();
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

#[test]
fn parallel_pdf_sync_does_not_deadlock_rayon_pool() {
    let docs = tempdir().unwrap();
    let store = tempdir().unwrap();
    for i in 0..20 {
        let path = docs.path().join(format!("doc_{i:02}.pdf"));
        fs::write(
            &path,
            build_minimal_pdf(&[
                &format!("BT /F1 12 Tf 72 720 Td (Estrada clause page one doc {i}) Tj ET"),
                &format!("BT /F1 12 Tf 72 720 Td (Followup details page two doc {i}) Tj ET"),
            ]),
        )
        .unwrap();
    }

    let index = hanap_core::index::SearchIndex::open_or_create(store.path()).unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let started = std::time::Instant::now();
    let summary =
        hanap_core::sync::sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();

    assert_eq!(summary.indexed, 20);
    assert_eq!(summary.skipped, 0);
    assert!(
        started.elapsed().as_secs_f64() < 5.0,
        "parallel PDF sync took too long (possible Rayon deadlock): {:?}",
        started.elapsed()
    );
}
