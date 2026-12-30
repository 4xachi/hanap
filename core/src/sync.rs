use crate::extract::{extract_text, is_supported_ext, normalize_ext, SkipReason};
use crate::index::{IndexError, SearchIndex};
use crate::manifest::{diff_manifest, EntryStatus, Manifest, ManifestEntry};
use crate::paths::{normalize_rel_path, strip_verbatim_prefix};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, UNIX_EPOCH};
use thiserror::Error;
use walkdir::{DirEntry, WalkDir};

const WRITER_HEAP_BYTES: usize = 64 * 1024 * 1024;
const PROGRESS_INTERVAL_MS: u128 = 100;
const PROGRESS_BATCH_COUNT: usize = 100;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    "$recycle.bin",
    "system volume information",
];

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("index error: {0}")]
    Index(#[from] IndexError),
    #[error("tantivy error: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncProgress {
    pub scanned: usize,
    pub total_discovered: usize,
    pub indexed: usize,
    pub updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
    pub no_text: usize,
    pub skipped: usize,
    pub current: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSummary {
    pub indexed: usize,
    pub updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
    pub no_text: usize,
    pub skipped: usize,
    pub cancelled: bool,
    pub elapsed_ms: f64,
    pub doc_count: u64,
}

struct ExtractTask {
    rel_path: String,
    abs_path: PathBuf,
    filename: String,
    ext: String,
    mtime_ns: u64,
    size_bytes: u64,
    is_update: bool,
}

struct ExtractOutcome {
    task: ExtractTask,
    result: Result<String, SkipReason>,
}

fn is_ignored_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
    IGNORED_DIRS.contains(&name.as_str())
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Synchronize an Indexed Folder into its Tantivy Index Store using incremental Manifest diffing.
pub fn sync_folder<F>(
    folder_root: &Path,
    store_dir: &Path,
    index: &SearchIndex,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SyncSummary, SyncError>
where
    F: FnMut(SyncProgress),
{
    let started = Instant::now();
    let manifest_path = store_dir.join("manifest.json");
    let folder_display = strip_verbatim_prefix(folder_root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let old_manifest = Manifest::load(&manifest_path, &folder_display);

    let mut disk: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut abs_map: BTreeMap<String, PathBuf> = BTreeMap::new();

    for entry in WalkDir::new(folder_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
    {
        if cancel.load(Ordering::Relaxed) {
            return Ok(SyncSummary {
                indexed: 0,
                updated: 0,
                deleted: 0,
                unchanged: 0,
                no_text: 0,
                skipped: 0,
                cancelled: true,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                doc_count: index.doc_count(),
            });
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = normalize_ext(path) else {
            continue;
        };
        if !is_supported_ext(&ext) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Some(rel_path) = normalize_rel_path(folder_root, path) else {
            continue;
        };
        let mtime_ns = file_mtime_ns(&meta);
        let size_bytes = meta.len();
        disk.insert(rel_path.clone(), (mtime_ns, size_bytes));
        abs_map.insert(rel_path, strip_verbatim_prefix(path.to_path_buf()));
    }

    let diff = diff_manifest(&old_manifest, &disk);
    let total_discovered = disk.len();
    let mut new_manifest = Manifest::empty(&folder_display);

    let mut unchanged = 0usize;
    let mut no_text = 0usize;
    let mut skipped = 0usize;

    for rel in &diff.unchanged {
        unchanged += 1;
        if let Some(prev) = old_manifest.entries.get(rel) {
            match prev.status {
                EntryStatus::NoText => no_text += 1,
                EntryStatus::Skipped => skipped += 1,
                EntryStatus::Ok => {}
            }
            new_manifest.entries.insert(rel.clone(), prev.clone());
        }
    }

    let mut tasks: Vec<ExtractTask> = Vec::with_capacity(diff.added.len() + diff.modified.len());
    for (rel, is_update) in diff
        .added
        .iter()
        .map(|r| (r, false))
        .chain(diff.modified.iter().map(|r| (r, true)))
    {
        let &(mtime_ns, size_bytes) = disk.get(rel).unwrap();
        let abs_path = abs_map.get(rel).unwrap().clone();
        let filename = abs_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.clone());
        let ext = normalize_ext(&abs_path).unwrap_or_default();
        tasks.push(ExtractTask {
            rel_path: rel.clone(),
            abs_path,
            filename,
            ext,
            mtime_ns,
            size_bytes,
            is_update,
        });
    }

    let mut writer = index.writer(WRITER_HEAP_BYTES)?;

    // Delete removed and modified documents by exact rel_path term first.
    let mut deleted = 0usize;
    for rel in &diff.deleted {
        index.delete_by_rel_path(&writer, rel);
        deleted += 1;
    }
    for rel in &diff.modified {
        index.delete_by_rel_path(&writer, rel);
    }

    let mut indexed = 0usize;
    let mut updated = 0usize;
    let mut scanned = unchanged;
    let mut last_emit = Instant::now();
    let chunk_size = PROGRESS_BATCH_COUNT.max(1);

    for chunk in tasks.chunks(chunk_size) {
        if cancel.load(Ordering::Relaxed) {
            writer.rollback()?;
            return Ok(SyncSummary {
                indexed,
                updated,
                deleted,
                unchanged,
                no_text,
                skipped,
                cancelled: true,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                doc_count: index.doc_count(),
            });
        }

        let outcomes: Vec<ExtractOutcome> = chunk
            .par_iter()
            .map(|task| {
                let result = if cancel.load(Ordering::Relaxed) {
                    Err(SkipReason::IoError("cancelled".into()))
                } else {
                    extract_text(&task.abs_path)
                };
                ExtractOutcome {
                    task: ExtractTask {
                        rel_path: task.rel_path.clone(),
                        abs_path: task.abs_path.clone(),
                        filename: task.filename.clone(),
                        ext: task.ext.clone(),
                        mtime_ns: task.mtime_ns,
                        size_bytes: task.size_bytes,
                        is_update: task.is_update,
                    },
                    result,
                }
            })
            .collect();

        if cancel.load(Ordering::Relaxed) {
            writer.rollback()?;
            return Ok(SyncSummary {
                indexed,
                updated,
                deleted,
                unchanged,
                no_text,
                skipped,
                cancelled: true,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                doc_count: index.doc_count(),
            });
        }

        let mut last_rel = String::new();
        for outcome in outcomes {
            scanned += 1;
            last_rel = outcome.task.rel_path.clone();
            match outcome.result {
                Ok(body) => {
                    index.add_document(
                        &writer,
                        &outcome.task.rel_path,
                        &outcome.task.abs_path.to_string_lossy(),
                        &outcome.task.filename,
                        &outcome.task.ext,
                        outcome.task.mtime_ns,
                        outcome.task.size_bytes,
                        &body,
                    );
                    if outcome.task.is_update {
                        updated += 1;
                    } else {
                        indexed += 1;
                    }
                    new_manifest.entries.insert(
                        outcome.task.rel_path,
                        ManifestEntry {
                            mtime_ns: outcome.task.mtime_ns,
                            size_bytes: outcome.task.size_bytes,
                            status: EntryStatus::Ok,
                        },
                    );
                }
                Err(reason) => {
                    if reason.is_no_text() {
                        no_text += 1;
                    } else {
                        skipped += 1;
                    }
                    // Omit transient I/O errors so next Sync retries locked files.
                    if !reason.is_retryable() {
                        let status = if reason.is_no_text() {
                            EntryStatus::NoText
                        } else {
                            EntryStatus::Skipped
                        };
                        new_manifest.entries.insert(
                            outcome.task.rel_path,
                            ManifestEntry {
                                mtime_ns: outcome.task.mtime_ns,
                                size_bytes: outcome.task.size_bytes,
                                status,
                            },
                        );
                    }
                }
            }
        }

        if last_emit.elapsed().as_millis() >= PROGRESS_INTERVAL_MS || scanned == total_discovered {
            on_progress(SyncProgress {
                scanned,
                total_discovered,
                indexed,
                updated,
                deleted,
                unchanged,
                no_text,
                skipped,
                current: last_rel,
            });
            last_emit = Instant::now();
        }
    }

    if cancel.load(Ordering::Relaxed) {
        writer.rollback()?;
        return Ok(SyncSummary {
            indexed,
            updated,
            deleted,
            unchanged,
            no_text,
            skipped,
            cancelled: true,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            doc_count: index.doc_count(),
        });
    }

    writer.commit()?;
    new_manifest.save_atomic(&manifest_path)?;
    index.reload()?;

    Ok(SyncSummary {
        indexed,
        updated,
        deleted,
        unchanged,
        no_text,
        skipped,
        cancelled: false,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        doc_count: index.doc_count(),
    })
}
