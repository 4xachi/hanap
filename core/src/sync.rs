use crate::extract::{
    extract_document, is_image_ext, is_supported_ext, normalize_ext, ExtractedDoc, SkipReason,
};
use crate::index::{IndexError, SearchIndex};
use crate::manifest::{diff_manifest, EntryStatus, Manifest, ManifestEntry};
use crate::paths::{normalize_rel_path, strip_verbatim_prefix};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, UNIX_EPOCH};
use thiserror::Error;

const WRITER_HEAP_BYTES: usize = 64 * 1024 * 1024;
const PROGRESS_INTERVAL_MS: u128 = 100;
const PROGRESS_BATCH_COUNT: usize = 32;
const INCREMENTAL_COMMIT_DOCS: usize = 1_000;
const INCREMENTAL_COMMIT_MS: u128 = 1_000;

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
    #[serde(default)]
    pub filename_only: usize,
    #[serde(default)]
    pub ocr_pending: usize,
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
    #[serde(default)]
    pub filename_only: usize,
    #[serde(default)]
    pub ocr_pending: usize,
    pub cancelled: bool,
    pub elapsed_ms: f64,
    pub doc_count: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct SyncConfig {
    pub ocr_enabled: bool,
    pub ocr_images: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            ocr_enabled: true,
            ocr_images: false,
        }
    }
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

enum TaskOutcome {
    Text(ExtractedDoc),
    FilenameOnly(EntryStatus, Option<String>),
    RetryableError,
}

struct CompletedTask {
    task: ExtractTask,
    outcome: TaskOutcome,
}

fn is_ignored_dir_path(path: &Path) -> bool {
    path.file_name()
        .map(|n| {
            let low = n.to_string_lossy().to_ascii_lowercase();
            IGNORED_DIRS.contains(&low.as_str())
        })
        .unwrap_or(false)
}

pub fn file_mtime_ns(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Synchronize an Indexed Folder into its Tantivy Index Store (Pass 1 + filename indexing for all files).
pub fn sync_folder<F>(
    folder_root: &Path,
    store_dir: &Path,
    index: &SearchIndex,
    cancel: &AtomicBool,
    on_progress: F,
) -> Result<SyncSummary, SyncError>
where
    F: FnMut(SyncProgress),
{
    sync_folder_with_config(
        folder_root,
        store_dir,
        index,
        cancel,
        SyncConfig::default(),
        on_progress,
    )
}

pub fn sync_folder_with_config<F>(
    folder_root: &Path,
    store_dir: &Path,
    index: &SearchIndex,
    cancel: &AtomicBool,
    config: SyncConfig,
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

    // Respect .gitignore, .hanapignore, and default ignored directories.
    let mut walker = WalkBuilder::new(folder_root);
    walker
        .follow_links(false)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .add_custom_ignore_filename(".hanapignore")
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_some_and(|ft| ft.is_dir()) {
                return !is_ignored_dir_path(e.path());
            }
            true
        });

    for entry in walker.build() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(SyncSummary {
                indexed: 0,
                updated: 0,
                deleted: 0,
                unchanged: 0,
                no_text: 0,
                skipped: 0,
                filename_only: 0,
                ocr_pending: 0,
                cancelled: true,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                doc_count: index.doc_count(),
            });
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path.file_name().is_some_and(|n| {
            let s = n.to_string_lossy();
            s == ".hanapignore" || s.starts_with("~$")
        }) {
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
    let mut filename_only = 0usize;
    let mut ocr_pending = 0usize;

    for rel in &diff.unchanged {
        unchanged += 1;
        if let Some(prev) = old_manifest.entries.get(rel) {
            match prev.status {
                EntryStatus::NoText => no_text += 1,
                EntryStatus::Skipped => skipped += 1,
                EntryStatus::FilenameOnly => filename_only += 1,
                EntryStatus::OcrPending => ocr_pending += 1,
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

    // If manifest was reset (e.g. version bump), clear stale Tantivy docs so we never duplicate rows.
    if old_manifest.entries.is_empty() && index.doc_count() > 0 {
        writer.delete_all_documents()?;
    }

    let mut deleted = 0usize;
    for rel in &diff.deleted {
        index.delete_by_rel_path(&writer, rel);
        deleted += 1;
    }
    for rel in &diff.modified {
        index.delete_by_rel_path(&writer, rel);
    }

    // Run fast non-PDF files first, then PDFs smallest-first so search populates quickly.
    tasks.sort_by_key(|t| (t.ext == "pdf", t.size_bytes));

    // Dedicated pool isolates blocking PDF timeout waits from lopdf/pdf-extract's global Rayon pool.
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 6);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .ok();

    let mut indexed = 0usize;
    let mut updated = 0usize;
    let mut scanned = unchanged;
    let mut last_emit = Instant::now();
    let mut last_commit = Instant::now();
    let mut docs_since_commit = 0usize;
    let mut committed_any = false;
    let chunk_size = PROGRESS_BATCH_COUNT.max(1);

    // Emit initial progress immediately after scanning disk so the UI never appears frozen.
    on_progress(SyncProgress {
        scanned,
        total_discovered,
        indexed,
        updated,
        deleted,
        unchanged,
        no_text,
        skipped,
        filename_only,
        ocr_pending,
        current: String::new(),
    });

    for chunk in tasks.chunks(chunk_size) {
        if cancel.load(Ordering::Relaxed) {
            if committed_any {
                new_manifest.save_atomic(&manifest_path)?;
                index.reload()?;
            } else {
                writer.rollback()?;
            }
            return Ok(SyncSummary {
                indexed,
                updated,
                deleted,
                unchanged,
                no_text,
                skipped,
                filename_only,
                ocr_pending,
                cancelled: true,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                doc_count: index.doc_count(),
            });
        }

        let map_task = |task: &ExtractTask| {
            let outcome = if cancel.load(Ordering::Relaxed) {
                TaskOutcome::RetryableError
            } else if is_supported_ext(&task.ext) {
                match extract_document(&task.abs_path) {
                    Ok(doc) => TaskOutcome::Text(doc),
                    Err(reason) if reason.is_retryable() => TaskOutcome::RetryableError,
                    Err(SkipReason::NoText) => {
                        if config.ocr_enabled && task.ext == "pdf" {
                            TaskOutcome::FilenameOnly(
                                EntryStatus::OcrPending,
                                Some("scanned PDF queued for OS-native OCR".into()),
                            )
                        } else {
                            TaskOutcome::FilenameOnly(
                                EntryStatus::NoText,
                                Some(SkipReason::NoText.detail()),
                            )
                        }
                    }
                    Err(reason) => TaskOutcome::FilenameOnly(
                        EntryStatus::Skipped,
                        Some(reason.detail()),
                    ),
                }
            } else if config.ocr_enabled && config.ocr_images && is_image_ext(&task.ext) {
                TaskOutcome::FilenameOnly(
                    EntryStatus::OcrPending,
                    Some("image queued for OS-native OCR".into()),
                )
            } else {
                TaskOutcome::FilenameOnly(EntryStatus::FilenameOnly, None)
            };

            CompletedTask {
                task: ExtractTask {
                    rel_path: task.rel_path.clone(),
                    abs_path: task.abs_path.clone(),
                    filename: task.filename.clone(),
                    ext: task.ext.clone(),
                    mtime_ns: task.mtime_ns,
                    size_bytes: task.size_bytes,
                    is_update: task.is_update,
                },
                outcome,
            }
        };

        let outcomes: Vec<CompletedTask> = match pool.as_ref() {
            Some(p) => p.install(|| chunk.par_iter().map(map_task).collect()),
            None => chunk.iter().map(map_task).collect(),
        };

        if cancel.load(Ordering::Relaxed) {
            if committed_any {
                new_manifest.save_atomic(&manifest_path)?;
                index.reload()?;
            } else {
                writer.rollback()?;
            }
            return Ok(SyncSummary {
                indexed,
                updated,
                deleted,
                unchanged,
                no_text,
                skipped,
                filename_only,
                ocr_pending,
                cancelled: true,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                doc_count: index.doc_count(),
            });
        }

        let mut last_rel = String::new();
        for item in outcomes {
            scanned += 1;
            last_rel = item.task.rel_path.clone();
            match item.outcome {
                TaskOutcome::Text(doc) => {
                    index.add_document_v2(
                        &writer,
                        &item.task.rel_path,
                        &item.task.abs_path.to_string_lossy(),
                        &item.task.filename,
                        &item.task.ext,
                        item.task.mtime_ns,
                        item.task.size_bytes,
                        "text",
                        doc.truncated,
                        &doc.sections,
                        &doc.body,
                    );
                    if item.task.is_update {
                        updated += 1;
                    } else {
                        indexed += 1;
                    }
                    docs_since_commit += 1;
                    new_manifest.entries.insert(
                        item.task.rel_path,
                        ManifestEntry {
                            mtime_ns: item.task.mtime_ns,
                            size_bytes: item.task.size_bytes,
                            status: EntryStatus::Ok,
                            skip_reason: None,
                            ocr_done: false,
                        },
                    );
                }
                TaskOutcome::FilenameOnly(status, reason) => {
                    // Index filename/path/metadata for EVERY file so Hanap replaces Everything too!
                    index.add_document_v2(
                        &writer,
                        &item.task.rel_path,
                        &item.task.abs_path.to_string_lossy(),
                        &item.task.filename,
                        &item.task.ext,
                        item.task.mtime_ns,
                        item.task.size_bytes,
                        "filename_only",
                        false,
                        &[],
                        "",
                    );
                    match status {
                        EntryStatus::NoText => no_text += 1,
                        EntryStatus::Skipped => skipped += 1,
                        EntryStatus::OcrPending => ocr_pending += 1,
                        EntryStatus::FilenameOnly => filename_only += 1,
                        EntryStatus::Ok => {}
                    }
                    docs_since_commit += 1;
                    new_manifest.entries.insert(
                        item.task.rel_path,
                        ManifestEntry {
                            mtime_ns: item.task.mtime_ns,
                            size_bytes: item.task.size_bytes,
                            status,
                            skip_reason: reason,
                            ocr_done: false,
                        },
                    );
                }
                TaskOutcome::RetryableError => {
                    skipped += 1;
                }
            }
        }

        // Incremental checkpoint commits during large initial syncs make results searchable immediately.
        if docs_since_commit >= INCREMENTAL_COMMIT_DOCS
            || (docs_since_commit > 0 && last_commit.elapsed().as_millis() >= INCREMENTAL_COMMIT_MS)
        {
            writer.commit()?;
            new_manifest.save_atomic(&manifest_path)?;
            index.reload()?;
            committed_any = true;
            docs_since_commit = 0;
            last_commit = Instant::now();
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
                filename_only,
                ocr_pending,
                current: last_rel,
            });
            last_emit = Instant::now();
        }
    }

    if cancel.load(Ordering::Relaxed) {
        if committed_any {
            new_manifest.save_atomic(&manifest_path)?;
            index.reload()?;
        } else {
            writer.rollback()?;
        }
        return Ok(SyncSummary {
            indexed,
            updated,
            deleted,
            unchanged,
            no_text,
            skipped,
            filename_only,
            ocr_pending,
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
        filename_only,
        ocr_pending,
        cancelled: false,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        doc_count: index.doc_count(),
    })
}

/// Incrementally re-index or remove a single file (used by the live `notify` watcher and Pass 2 OCR).
pub fn upsert_single_file(
    folder_root: &Path,
    store_dir: &Path,
    index: &SearchIndex,
    abs_path: &Path,
    config: SyncConfig,
) -> Result<(), SyncError> {
    let manifest_path = store_dir.join("manifest.json");
    let folder_display = strip_verbatim_prefix(folder_root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let Some(rel_path) = normalize_rel_path(folder_root, abs_path) else {
        return Ok(());
    };
    if abs_path.file_name().is_some_and(|n| {
        let s = n.to_string_lossy();
        s == ".hanapignore" || s.starts_with("~$")
    }) {
        return Ok(());
    }

    let mut manifest = Manifest::load(&manifest_path, &folder_display);
    let mut writer = index.writer(16 * 1024 * 1024)?;
    index.delete_by_rel_path(&writer, &rel_path);

    if !abs_path.exists() || !abs_path.is_file() {
        manifest.entries.remove(&rel_path);
        writer.commit()?;
        manifest.save_atomic(&manifest_path)?;
        index.reload()?;
        return Ok(());
    }

    let meta = std::fs::metadata(abs_path)?;
    let mtime_ns = file_mtime_ns(&meta);
    let size_bytes = meta.len();
    let clean_abs = strip_verbatim_prefix(abs_path.to_path_buf());
    let filename = clean_abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| rel_path.clone());
    let ext = normalize_ext(&clean_abs).unwrap_or_default();

    if is_supported_ext(&ext) {
        match extract_document(&clean_abs) {
            Ok(doc) => {
                index.add_document_v2(
                    &writer,
                    &rel_path,
                    &clean_abs.to_string_lossy(),
                    &filename,
                    &ext,
                    mtime_ns,
                    size_bytes,
                    "text",
                    doc.truncated,
                    &doc.sections,
                    &doc.body,
                );
                manifest.entries.insert(
                    rel_path,
                    ManifestEntry {
                        mtime_ns,
                        size_bytes,
                        status: EntryStatus::Ok,
                        skip_reason: None,
                        ocr_done: false,
                    },
                );
            }
            Err(reason) => {
                let (status, r_str) = if reason.is_no_text() && config.ocr_enabled && ext == "pdf" {
                    (EntryStatus::OcrPending, Some("scanned PDF queued for OS-native OCR".into()))
                } else if reason.is_no_text() {
                    (EntryStatus::NoText, Some(reason.detail()))
                } else {
                    (EntryStatus::Skipped, Some(reason.detail()))
                };
                index.add_document_v2(
                    &writer,
                    &rel_path,
                    &clean_abs.to_string_lossy(),
                    &filename,
                    &ext,
                    mtime_ns,
                    size_bytes,
                    "filename_only",
                    false,
                    &[],
                    "",
                );
                manifest.entries.insert(
                    rel_path,
                    ManifestEntry {
                        mtime_ns,
                        size_bytes,
                        status,
                        skip_reason: r_str,
                        ocr_done: false,
                    },
                );
            }
        }
    } else {
        let is_img_ocr = config.ocr_enabled && config.ocr_images && is_image_ext(&ext);
        let status = if is_img_ocr {
            EntryStatus::OcrPending
        } else {
            EntryStatus::FilenameOnly
        };
        index.add_document_v2(
            &writer,
            &rel_path,
            &clean_abs.to_string_lossy(),
            &filename,
            &ext,
            mtime_ns,
            size_bytes,
            "filename_only",
            false,
            &[],
            "",
        );
        manifest.entries.insert(
            rel_path,
            ManifestEntry {
                mtime_ns,
                size_bytes,
                status,
                skip_reason: if is_img_ocr {
                    Some("image queued for OS-native OCR".into())
                } else {
                    None
                },
                ocr_done: false,
            },
        );
    }

    writer.commit()?;
    manifest.save_atomic(&manifest_path)?;
    index.reload()?;
    Ok(())
}

/// Apply completed Pass 2 OCR text back into Tantivy and mark Manifest entry `ocr_done = true`.
pub fn apply_ocr_result(
    folder_root: &Path,
    store_dir: &Path,
    index: &SearchIndex,
    rel_path: &str,
    result: Result<ExtractedDoc, SkipReason>,
) -> Result<(), SyncError> {
    let manifest_path = store_dir.join("manifest.json");
    let folder_display = strip_verbatim_prefix(folder_root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let abs_path = strip_verbatim_prefix(folder_root.join(rel_path));
    let Ok(meta) = std::fs::metadata(&abs_path) else {
        return Ok(());
    };
    let mtime_ns = file_mtime_ns(&meta);
    let size_bytes = meta.len();
    let filename = abs_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| rel_path.to_owned());
    let ext = normalize_ext(&abs_path).unwrap_or_default();

    let mut manifest = Manifest::load(&manifest_path, &folder_display);
    let mut writer = index.writer(16 * 1024 * 1024)?;

    match result {
        Ok(doc) => {
            index.delete_by_rel_path(&writer, rel_path);
            index.add_document_v2(
                &writer,
                rel_path,
                &abs_path.to_string_lossy(),
                &filename,
                &ext,
                mtime_ns,
                size_bytes,
                "ocr",
                doc.truncated,
                &doc.sections,
                &doc.body,
            );
            manifest.entries.insert(
                rel_path.to_owned(),
                ManifestEntry {
                    mtime_ns,
                    size_bytes,
                    status: EntryStatus::Ok,
                    skip_reason: None,
                    ocr_done: true,
                },
            );
        }
        Err(reason) => {
            manifest.entries.insert(
                rel_path.to_owned(),
                ManifestEntry {
                    mtime_ns,
                    size_bytes,
                    status: EntryStatus::NoText,
                    skip_reason: Some(reason.detail()),
                    ocr_done: true,
                },
            );
        }
    }

    writer.commit()?;
    manifest.save_atomic(&manifest_path)?;
    index.reload()?;
    Ok(())
}
