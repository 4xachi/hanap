use hanap_core::index::SearchIndex;
use hanap_core::sync::sync_folder;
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
        "The force majeure clause protects both parties when <script>&events</script> happen.",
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
        "indemnity appears once inside a log entry.",
    )
    .unwrap();
    fs::write(docs.path().join("empty.txt"), "   \n\t  ").unwrap();
    fs::write(docs.path().join("corrupt.docx"), b"not a zip file").unwrap();

    let index = SearchIndex::open_or_create(store.path()).unwrap();
    let cancel = AtomicBool::new(false);

    let first = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(first.indexed, 4);
    assert_eq!(first.updated, 0);
    assert_eq!(first.deleted, 0);
    assert_eq!(first.no_text, 1);
    assert_eq!(first.skipped, 1);
    assert!(!first.cancelled);
    assert_eq!(first.doc_count, 4);

    // Ignored .git directory must not be indexed.
    let ignored = index.search("sentinelignore", &[], 10).unwrap();
    assert_eq!(ignored.total, 0);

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

    // Lenient query parsing (unclosed quote must not error).
    let lenient = index.search(r#""force"#, &[], 10).unwrap();
    assert!(lenient.total >= 1);

    // Extension filter (single & Text group).
    let md_only = index.search("force", &["md".to_string()], 10).unwrap();
    assert_eq!(md_only.total, 1);
    assert_eq!(md_only.hits[0].filename, "beta.md");

    // Filename boost (2.5x) should put indemnity_guide.txt ahead of body_only.log.
    let boosted = index.search("indemnity", &[], 10).unwrap();
    assert!(boosted.total >= 2);
    assert_eq!(boosted.hits[0].filename, "indemnity_guide.txt");

    // Re-sync with no changes keeps no_text/skipped cached and skips unchanged files.
    let resync_noop = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(resync_noop.indexed, 0);
    assert_eq!(resync_noop.updated, 0);
    assert_eq!(resync_noop.deleted, 0);
    assert_eq!(resync_noop.unchanged, 6); // 4 ok + 1 no_text + 1 skipped
    assert_eq!(resync_noop.no_text, 1);
    assert_eq!(resync_noop.skipped, 1);

    // Incremental diff: add 1, modify 1, delete 1.
    fs::write(docs.path().join("gamma.json"), r#"{"term":"subrogation"}"#).unwrap();
    fs::write(docs.path().join("alpha.txt"), "Updated clause now mentions arbitration only.").unwrap();
    fs::remove_file(docs.path().join("beta.md")).unwrap();

    let inc = sync_folder(docs.path(), store.path(), &index, &cancel, |_| {}).unwrap();
    assert_eq!(inc.indexed, 1);
    assert_eq!(inc.updated, 1);
    assert_eq!(inc.deleted, 1);
    assert_eq!(inc.doc_count, 4);

    assert_eq!(index.search("subrogation", &[], 10).unwrap().total, 1);
    assert_eq!(index.search("arbitration", &[], 10).unwrap().total, 1);
    assert_eq!(index.search("draft", &[], 10).unwrap().total, 0);
    assert_eq!(index.search(r#""force majeure""#, &[], 10).unwrap().total, 0);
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

    fs::write(docs.path().join("new.txt"), "should not commit").unwrap();
    let pre_cancelled = AtomicBool::new(true);
    let cancelled = sync_folder(docs.path(), store.path(), &index, &pre_cancelled, |_| {}).unwrap();
    assert!(cancelled.cancelled);
    assert_eq!(index.doc_count(), 1);
    assert_eq!(index.search("original", &[], 10).unwrap().total, 1);
    assert_eq!(index.search("commit", &[], 10).unwrap().total, 0);
}
