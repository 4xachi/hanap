use hanap_core::index::SearchOptions;
use hanap_core::workspace::WorkspaceManager;
use std::fs;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[test]
fn multi_folder_merged_search_and_scoping() {
    let base = tempdir().unwrap();
    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();

    fs::write(dir_a.path().join("alpha.txt"), "SharedToken in workspace alpha").unwrap();
    fs::write(dir_b.path().join("beta.md"), "SharedToken in workspace beta").unwrap();

    let mgr = WorkspaceManager::open_with_base(base.path().to_path_buf());
    let wa = mgr.add_folder(dir_a.path(), false, false).unwrap();
    let wb = mgr.add_folder(dir_b.path(), false, false).unwrap();

    let cancel = AtomicBool::new(false);
    mgr.sync_workspace(&wa.id, &cancel, |_| {}).unwrap();
    mgr.sync_workspace(&wb.id, &cancel, |_| {}).unwrap();

    let opts = SearchOptions {
        query: "SharedToken".into(),
        limit: 10,
        ..Default::default()
    };
    let all = mgr.search_all(None, &opts).unwrap();
    assert_eq!(all.total, 2);
    assert_eq!(all.facets.get("txt").copied(), Some(1));
    assert_eq!(all.facets.get("md").copied(), Some(1));

    let only_a = mgr.search_all(Some(&wa.id), &opts).unwrap();
    assert_eq!(only_a.total, 1);
    assert_eq!(only_a.hits[0].filename, "alpha.txt");
}

#[test]
fn live_watcher_picks_up_create_edit_and_delete() {
    let base = tempdir().unwrap();
    let docs = tempdir().unwrap();

    let mgr = WorkspaceManager::open_with_base(base.path().to_path_buf());
    let ws = mgr.add_folder(docs.path(), false, false).unwrap();
    let cancel = AtomicBool::new(false);
    mgr.sync_workspace(&ws.id, &cancel, |_| {}).unwrap();

    let wait_for = |query: &str, expected: usize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let res = mgr
                .search_all(
                    None,
                    &SearchOptions {
                        query: query.into(),
                        limit: 10,
                        ..Default::default()
                    },
                )
                .unwrap();
            if res.total == expected {
                return;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for {query} == {expected}, got {}", res.total);
            }
            thread::sleep(Duration::from_millis(80));
        }
    };

    let target = docs.path().join("live_note.txt");
    fs::write(&target, "WatcherCreatedSentinel").unwrap();
    wait_for("WatcherCreatedSentinel", 1);

    fs::write(&target, "WatcherUpdatedSentinel").unwrap();
    wait_for("WatcherUpdatedSentinel", 1);

    fs::remove_file(&target).unwrap();
    wait_for("WatcherUpdatedSentinel", 0);
}
