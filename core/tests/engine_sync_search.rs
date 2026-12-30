use hanap_core::index::{SearchIndex, SearchMode, SearchOptions, SortBy};
use hanap_core::sync::{sync_folder, sync_folder_with_config, SyncConfig};
use std::fs;
use std::sync::atomic::AtomicBool;
use tempfile::tempdir;

#[test]
fn sync_search_filter_boost_snippets_and_incremental_diff() {
    let docs = tempdir().unwrap();
    let store = tempdir().unwrap();

    fs::create_dir_all(docs.path().join(".git")).unwrap();
    fs::write(docs.path().join(".git/ignored.txt"), "sentinelignore").unwrap();

    fs::write(
        docs.path().join("alpha.txt"),
        "The force majeure clause protects both parties when <script>&events</script> happen in a café.",
    )
    .unwrap();
    fs::write(
        docs.path().join("beta.md"),
        "Draft notes mentioning force majeure and indemnity obligations.",
    )
    .unwrap();
    fs::write(
        docs.path().join("indemnity_guide.txt"),
        "General guidance for counsel without repeating the title word often.",
    )
    .unwrap();
    fs::write(
        docs.path().join("body_only.log"),
        "indemnity appears once inside a log entry invoice 2026.",
    )
    .unwrap();
    fs::write(docs.path().join("empty.txt"), "   \n\t  ").unwrap();
    fs::write(docs.path().join("corrupt.docx"), b"not a zip file").unwrap();
    fs::write(docs.path().join("backup_2026.zip"), b"fakezip").unwrap();

    let index = SearchIndex::open_or_create(store.path()).unwrap();
    let cancel = AtomicBool::new(false);

    let first = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(first.indexed, 4);
    assert_eq!(first.updated, 0);
    assert_eq!(first.deleted, 0);
    assert_eq!(first.no_text, 1);
    assert_eq!(first.skipped, 1);
    assert_eq!(first.filename_only, 1); // backup_2026.zip
    assert!(!first.cancelled);
    assert_eq!(first.doc_count, 7); // ALL files indexed (text + filename_only)!

    // Ignored .git directory must not be indexed.
    assert_eq!(index.search("sentinelignore", &[], 10).unwrap().total, 0);

    // Unsupported archive IS searchable by filename!
    let zip_hit = index.search("backup", &[], 10).unwrap();
    assert_eq!(zip_hit.total, 1);
    assert_eq!(zip_hit.hits[0].filename, "backup_2026.zip");
    assert_eq!(zip_hit.hits[0].index_kind, "filename_only");

    // Live prefix matching: "invoic" -> "invoice".
    let pref = index.search("invoic", &[], 10).unwrap();
    assert_eq!(pref.total, 1);
    assert_eq!(pref.hits[0].filename, "body_only.log");

    // Diacritic folding: "cafe" matches "café".
    let folded = index.search("cafe", &[], 10).unwrap();
    assert_eq!(folded.total, 1);
    assert_eq!(folded.hits[0].filename, "alpha.txt");

    // Fuzzy mode: 1-char typo "indemnty" matches "indemnity".
    let fuzzy = index
        .search_with_options(&SearchOptions {
            query: "indemnty".into(),
            mode: SearchMode::Fuzzy,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(fuzzy.total >= 2, "expected fuzzy hits, got {}", fuzzy.total);

    // Regex mode.
    let rx = index
        .search_with_options(&SearchOptions {
            query: "majeu.e".into(),
            mode: SearchMode::Regex,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rx.total, 2);

    // Invalid regex reports syntax_warning cleanly instead of failing.
    let bad_rx = index
        .search_with_options(&SearchOptions {
            query: "[unclosed".into(),
            mode: SearchMode::Regex,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(bad_rx.syntax_warning.is_some());

    // Phrase query + structured snippet preserving raw <script>& text.
    let phrase = index.search(r#""force majeure""#, &[], 10).unwrap();
    assert_eq!(phrase.total, 2);
    let alpha = phrase.hits.iter().find(|h| h.filename == "alpha.txt").unwrap();
    assert!(alpha.snippet.iter().any(|f| f.hit && f.text.to_lowercase().contains("force")));
    let joined: String = alpha.snippet.iter().map(|f| f.text.as_str()).collect();
    assert!(joined.contains("<script>&events</script>"), "got: {joined:?}");

    // Exclusion query.
    let excl = index.search("force majeure -draft", &[], 10).unwrap();
    assert_eq!(excl.total, 1);
    assert_eq!(excl.hits[0].filename, "alpha.txt");

    // Extension filter via inline directive `ext:md`.
    let md_only = index.search("force ext:md", &[], 10).unwrap();
    assert_eq!(md_only.total, 1);
    assert_eq!(md_only.hits[0].filename, "beta.md");

    // Filename boost puts indemnity_guide.txt ahead of body_only.log.
    let boosted = index.search("indemnity", &[], 10).unwrap();
    assert!(boosted.total >= 2);
    assert_eq!(boosted.hits[0].filename, "indemnity_guide.txt");

    // Re-sync with no changes skips everything cleanly.
    let resync_noop = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(resync_noop.indexed, 0);
    assert_eq!(resync_noop.updated, 0);
    assert_eq!(resync_noop.deleted, 0);
    assert_eq!(resync_noop.unchanged, 7);

    // Incremental diff: add 1, modify 1, delete 1.
    fs::write(docs.path().join("gamma.json"), r#"{"term":"subrogation"}"#).unwrap();
    fs::write(docs.path().join("alpha.txt"), "Updated clause now mentions arbitration only.").unwrap();
    fs::remove_file(docs.path().join("beta.md")).unwrap();

    let inc = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(inc.indexed, 1);
    assert_eq!(inc.updated, 1);
    assert_eq!(inc.deleted, 1);
    assert_eq!(inc.doc_count, 7);

    assert_eq!(index.search("subrogation", &[], 10).unwrap().total, 1);
    assert_eq!(index.search("arbitration", &[], 10).unwrap().total, 1);
    assert_eq!(index.search(r#""force majeure""#, &[], 10).unwrap().total, 0);
}

#[test]
fn facets_and_ext_filter_work_accurately_past_200_hits() {
    let docs = tempdir().unwrap();
    let store = tempdir().unwrap();

    // 250 .txt files with higher keyword density + 3 .md files with 1 match each.
    for i in 0..250 {
        fs::write(
            docs.path().join(format!("noise_{i:03}.txt")),
            "compliance compliance compliance compliance compliance",
        )
        .unwrap();
    }
    for i in 0..3 {
        fs::write(docs.path().join(format!("policy_{i}.md")), "compliance").unwrap();
    }

    let index = SearchIndex::open_or_create(store.path()).unwrap();
    let cancel = AtomicBool::new(false);
    sync_folder_with_config(
        docs.path(),
        store.path(),
        &index,
        &cancel,
        SyncConfig {
            ocr_enabled: false,
            ocr_images: false,
        },
        |_| {},
    )
    .unwrap();

    // True Tantivy facet counts must report ALL 250 txt + 3 md even with limit = 20.
    let all = index
        .search_with_options(&SearchOptions {
            query: "compliance".into(),
            limit: 20,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all.total, 253);
    assert_eq!(all.facets.get("txt").copied(), Some(250));
    assert_eq!(all.facets.get("md").copied(), Some(3));

    // Filtering by md returns ALL 3 markdown files even though 250 txt docs outrank them!
    let md_only = index
        .search_with_options(&SearchOptions {
            query: "compliance".into(),
            exts: vec!["md".into()],
            limit: 20,
            sort: SortBy::Name,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(md_only.total, 3);
    assert_eq!(md_only.hits.len(), 3);
    assert_eq!(md_only.hits[0].filename, "policy_0.md");

    // Offset pagination returns non-overlapping pages.
    let p1 = index
        .search_with_options(&SearchOptions {
            query: "compliance".into(),
            limit: 5,
            offset: 0,
            sort: SortBy::Name,
            ..Default::default()
        })
        .unwrap();
    let p2 = index
        .search_with_options(&SearchOptions {
            query: "compliance".into(),
            limit: 5,
            offset: 5,
            sort: SortBy::Name,
            ..Default::default()
        })
        .unwrap();
    assert_ne!(p1.hits[0].filename, p2.hits[0].filename);
}

#[test]
fn cancelled_sync_leaves_prior_committed_index_intact() {
    let docs = tempdir().unwrap();
    let store = tempdir().unwrap();

    fs::write(docs.path().join("keep.txt"), "original committed document").unwrap();
    let index = SearchIndex::open_or_create(store.path()).unwrap();
    let cancel = AtomicBool::new(false);

    let ok = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(ok.doc_count, 1);

    fs::write(docs.path().join("new.txt"), "uncommitted_sentinel").unwrap();
    let pre_cancelled = AtomicBool::new(true);
    let cancelled = sync_folder(docs.path(), store.path(), &index, &pre_cancelled, |_| {}).unwrap();
    assert!(cancelled.cancelled);
    assert_eq!(index.doc_count(), 1);
    assert_eq!(index.search("original", &[], 10).unwrap().total, 1);
    assert_eq!(index.search("uncommitted_sentinel", &[], 10).unwrap().total, 0);
}
