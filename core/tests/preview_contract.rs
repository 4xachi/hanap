use hanap_core::preview::render_file_preview;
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

#[test]
fn docx_preview_preserves_formatting_and_escapes_xss() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("resume.docx");
    write_zip(
        &path,
        &[
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships>
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://github.com/4xachi" TargetMode="External"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="javascript:alert(1)" TargetMode="External"/>
</Relationships>"#,
            ),
            (
                "word/styles.xml",
                r#"<w:styles>
  <w:style w:type="paragraph" w:default="1" w:styleId="Normal">
    <w:rPr><w:rFonts w:ascii="Calibri"/><w:sz w:val="22"/></w:rPr>
  </w:style>
</w:styles>"#,
            ),
            (
                "word/document.xml",
                r#"<w:document><w:body>
<w:p>
  <w:pPr><w:jc w:val="center"/></w:pPr>
  <w:r><w:rPr><w:b/><w:sz w:val="48"/><w:color w:val="1F4E79"/></w:rPr><w:t>John Mark Estrada</w:t></w:r>
</w:p>
<w:p>
  <w:pPr><w:pBdr><w:bottom w:val="single" w:sz="6" w:color="1F4E79"/></w:pBdr></w:pPr>
  <w:r><w:rPr><w:b/><w:color w:val="1F4E79"/></w:rPr><w:t>WORK EXPERIENCE</w:t></w:r>
</w:p>
<w:p>
  <w:pPr><w:tabs><w:tab w:val="right" w:pos="9360"/></w:tabs></w:pPr>
  <w:r><w:rPr><w:b/></w:rPr><w:t>Lead Intern</w:t></w:r>
  <w:r><w:tab/></w:r>
  <w:r><w:t>Aug 2026 - Nov 2026</w:t></w:r>
</w:p>
<w:p>
  <w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr>
  <w:r><w:t>Built APIs &lt;script&gt;alert(1)&lt;/script&gt;</w:t></w:r>
</w:p>
<w:p>
  <w:hyperlink r:id="rId1"><w:r><w:t>GitHub</w:t></w:r></w:hyperlink>
  <w:hyperlink r:id="rId2"><w:r><w:t>BadLink</w:t></w:r></w:hyperlink>
</w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>CellA</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>CellB</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
</w:body></w:document>"#,
            ),
        ],
    );

    let prev = render_file_preview(&path).unwrap();
    assert_eq!(prev.kind, "docx");
    let html = prev.html.expect("docx html");
    assert!(html.contains("text-align:center;"));
    assert!(html.contains("color:#1F4E79;"));
    assert!(html.contains("font-size:24.0pt;"));
    assert!(html.contains("font-weight:700;"));
    assert!(html.contains("border-bottom:"));
    assert!(html.contains("class=\"docx-tab-row\""));
    assert!(html.contains("class=\"docx-li\""));
    assert!(html.contains("class=\"docx-table\""));
    assert!(html.contains("href=\"https://github.com/4xachi\""));
    assert!(!html.contains("javascript:alert(1)"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
}

#[test]
fn pptx_and_eml_and_simple_kinds_render_properly() {
    let dir = tempdir().unwrap();

    let pptx = dir.path().join("deck.pptx");
    write_zip(
        &pptx,
        &[
            (
                "ppt/slides/slide1.xml",
                r#"<p:sld><a:p><a:r><a:t>Q4 Revenue</a:t></a:r></a:p><a:p><a:r><a:t>Up 24 percent</a:t></a:r></a:p></p:sld>"#,
            ),
            (
                "ppt/notesSlides/notesSlide1.xml",
                r#"<p:notes><a:p><a:r><a:t>Mention new client</a:t></a:r></a:p></p:notes>"#,
            ),
        ],
    );
    let sp = render_file_preview(&pptx).unwrap();
    assert_eq!(sp.kind, "slides");
    let slides = sp.slides.unwrap();
    assert_eq!(slides.len(), 1);
    assert_eq!(slides[0].title, "Q4 Revenue");
    assert_eq!(slides[0].blocks, vec!["Up 24 percent"]);
    assert_eq!(slides[0].notes.as_deref(), Some("Mention new client"));

    let eml = dir.path().join("note.eml");
    fs::write(&eml, "From: alice@example.com\nTo: bob@example.com\nSubject: Contract\n\nBody text here.").unwrap();
    let ep = render_file_preview(&eml).unwrap();
    assert_eq!(ep.kind, "email");
    let email = ep.email.unwrap();
    assert_eq!(email.subject, "Contract");
    assert!(email.body.contains("Body text here."));

    let pdf = dir.path().join("a.pdf");
    fs::write(&pdf, b"%PDF-1.4").unwrap();
    assert_eq!(render_file_preview(&pdf).unwrap().kind, "pdf");

    let img = dir.path().join("a.png");
    fs::write(&img, b"\x89PNG").unwrap();
    assert_eq!(render_file_preview(&img).unwrap().kind, "image");
}

#[test]
fn sync_skips_office_temp_lock_files() {
    let docs = tempdir().unwrap();
    let store = tempdir().unwrap();
    fs::write(docs.path().join("real.txt"), "Estrada resume").unwrap();
    fs::write(docs.path().join("~$real.docx"), "lockfile").unwrap();

    let index = hanap_core::index::SearchIndex::open_or_create(store.path()).unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let summary = hanap_core::sync::sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(summary.doc_count, 1);
}

#[test]
fn docx_theme_exact_line_height_spacing_page_setup_numbering_and_cache() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("native.docx");
    write_zip(
        &path,
        &[
            (
                "word/theme/theme1.xml",
                r#"<a:theme>
  <a:themeElements>
    <a:clrScheme>
      <a:accent1><a:srgbClr val="155775"/></a:accent1>
    </a:clrScheme>
    <a:fontScheme>
      <a:majorFont><a:latin typeface="Georgia"/></a:majorFont>
      <a:minorFont><a:latin typeface="Calibri"/></a:minorFont>
    </a:fontScheme>
  </a:themeElements>
</a:theme>"#,
            ),
            (
                "word/styles.xml",
                r#"<w:styles>
  <w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:asciiTheme="minorHAnsi"/></w:rPr></w:rPrDefault></w:docDefaults>
  <w:latentStyles w:count="2"><w:lsdException w:name="Bad"/></w:latentStyles>
  <w:style w:type="paragraph" w:styleId="Heading1">
    <w:pPr><w:spacing w:before="240" w:after="100" w:line="320" w:lineRule="exact"/></w:pPr>
    <w:rPr><w:b/><w:color w:themeColor="accent1"/><w:spacing w:val="19"/></w:rPr>
    <w:tblStylePr w:type="firstRow"><w:rPr><w:color w:val="FF0000"/></w:rPr></w:tblStylePr>
  </w:style>
</w:styles>"#,
            ),
            (
                "word/numbering.xml",
                r#"<w:numbering>
  <w:abstractNum w:abstractNumId="60">
    <w:lvl w:ilvl="0">
      <w:numFmt w:val="bullet"/>
      <w:lvlText w:val="▪"/>
      <w:pPr><w:ind w:left="300" w:hanging="260"/></w:pPr>
      <w:rPr><w:color w:val="155775"/></w:rPr>
    </w:lvl>
  </w:abstractNum>
  <w:num w:numId="60"><w:abstractNumId w:val="60"/></w:num>
</w:numbering>"#,
            ),
            (
                "word/document.xml",
                r#"<w:document><w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>EXPERIENCE</w:t></w:r><w:del><w:r><w:t>DELETED_TEXT</w:t></w:r></w:del></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="60"/></w:numPr></w:pPr><w:r><w:t>Bullet item</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Borderless</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:tbl><w:tblPr><w:tblStyle w:val="TableGrid"/></w:tblPr><w:tr><w:tc><w:p><w:r><w:t>Gridded</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="780" w:right="900" w:bottom="660" w:left="900"/></w:sectPr>
</w:body></w:document>"#,
            ),
        ],
    );

    let t0 = std::time::Instant::now();
    let p1 = render_file_preview(&path).unwrap();
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = std::time::Instant::now();
    let p2 = render_file_preview(&path).unwrap();
    let cached_ms = t1.elapsed().as_secs_f64() * 1000.0;
    eprintln!("docx preview cold={cold_ms:.3} ms cached={cached_ms:.3} ms");

    let html = p1.html.unwrap();
    assert_eq!(html, p2.html.unwrap());
    assert!(html.contains("class=\"docx-sheet\" style=\"width:612.0pt;min-height:792.0pt;padding:39.0pt 45.0pt 33.0pt 45.0pt;\""));
    assert!(html.contains("line-height:16.0pt;"));
    assert!(html.contains("letter-spacing:0.95pt;"));
    assert!(html.contains("color:#155775;"));
    assert!(html.contains("font-family:'Calibri'"));
    assert!(!html.contains("#FF0000"), "tblStylePr must not pollute Heading1");
    assert!(!html.contains("DELETED_TEXT"), "tracked deletions must be excluded");
    assert!(html.contains("▪"));
    assert!(html.contains("padding-left:2.0pt;"));
    assert!(html.contains("<table class=\"docx-table\">"));
    assert!(html.contains("<table class=\"docx-table grid\">"));
}
