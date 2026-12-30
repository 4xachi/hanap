use crate::index::{DocumentDetail, IndexError, SearchHit, SearchIndex, SearchOptions, SearchResult, SortBy};
use crate::manifest::{Manifest, SkippedFileInfo};
use crate::ocr::ocr_file;
use crate::paths::{canonicalize_folder, default_index_base_dir, folder_id, index_store_dir_with_base};
use crate::preview::{render_file_preview, FilePreview};
use crate::sync::{apply_ocr_result, sync_folder_with_config, upsert_single_file, SyncConfig, SyncSummary};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WATCH_DEBOUNCE_MS: u64 = 450;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub id: String,
    pub path: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub ocr_enabled: bool,
    #[serde(default)]
    pub ocr_images: bool,
    #[serde(default = "default_true")]
    pub active: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatus {
    pub id: String,
    pub name: String,
    pub path: String,
    pub doc_count: u64,
    pub ocr_enabled: bool,
    pub ocr_images: bool,
    pub ocr_pending: usize,
    pub skipped: usize,
    pub active: bool,
}

struct OpenWorkspace {
    config: WorkspaceConfig,
    store_dir: PathBuf,
    index: Arc<SearchIndex>,
    watcher: Option<RecommendedWatcher>,
    watcher_stop: Arc<AtomicBool>,
}

impl Drop for OpenWorkspace {
    fn drop(&mut self) {
        self.watcher_stop.store(true, Ordering::Relaxed);
        self.watcher = None;
    }
}

/// Manages multiple simultaneously indexed folders with merged Tantivy search,
/// debounced live `notify` watchers, and a low-priority Pass 2 OS-native OCR worker.
pub struct WorkspaceManager {
    base_dir: PathBuf,
    config_file: PathBuf,
    workspaces: Arc<Mutex<Vec<OpenWorkspace>>>,
    ocr_cancel: Arc<AtomicBool>,
}

impl WorkspaceManager {
    pub fn open_default() -> Self {
        Self::open_with_base(default_index_base_dir())
    }

    pub fn open_with_base(base_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&base_dir);
        let config_file = base_dir.join("workspaces.json");
        let mgr = Self {
            base_dir,
            config_file,
            workspaces: Arc::new(Mutex::new(Vec::new())),
            ocr_cancel: Arc::new(AtomicBool::new(false)),
        };
        mgr.load_saved();
        mgr
    }

    fn load_saved(&self) {
        let Ok(raw) = fs::read_to_string(&self.config_file) else {
            return;
        };
        let Ok(configs) = serde_json::from_str::<Vec<WorkspaceConfig>>(&raw) else {
            return;
        };
        for cfg in configs {
            let p = PathBuf::from(&cfg.path);
            if p.is_dir() {
                let _ = self.open_workspace_internal(cfg, false);
            }
        }
    }

    fn save_configs(&self) {
        let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        let list: Vec<WorkspaceConfig> = guard.iter().map(|w| w.config.clone()).collect();
        if let Ok(bytes) = serde_json::to_vec_pretty(&list) {
            let tmp = self.config_file.with_extension("json.tmp");
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(tmp, &self.config_file);
            }
        }
    }

    pub fn add_folder(&self, raw_path: &Path, ocr_enabled: bool, ocr_images: bool) -> Result<WorkspaceConfig, String> {
        if !raw_path.exists() {
            return Err(format!("Folder does not exist: {}", raw_path.display()));
        }
        if !raw_path.is_dir() {
            return Err(format!("Path is not a directory: {}", raw_path.display()));
        }
        let canonical = canonicalize_folder(raw_path).map_err(|e| e.to_string())?;
        let id = folder_id(&canonical);
        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| canonical.to_string_lossy().into_owned());
        let cfg = WorkspaceConfig {
            id,
            path: canonical.to_string_lossy().into_owned(),
            name,
            ocr_enabled,
            ocr_images,
            active: true,
        };
        self.open_workspace_internal(cfg.clone(), true)?;
        Ok(cfg)
    }

    fn open_workspace_internal(&self, cfg: WorkspaceConfig, save: bool) -> Result<(), String> {
        {
            let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            if guard.iter().any(|w| w.config.id == cfg.id) {
                return Ok(());
            }
        }

        let canonical = PathBuf::from(&cfg.path);
        let store_dir = index_store_dir_with_base(&self.base_dir, &canonical);
        let index = Arc::new(SearchIndex::open_or_create(&store_dir).map_err(|e| e.to_string())?);
        let watcher_stop = Arc::new(AtomicBool::new(false));
        let watcher = start_debounced_watcher(
            canonical.clone(),
            store_dir.clone(),
            index.clone(),
            SyncConfig {
                ocr_enabled: cfg.ocr_enabled,
                ocr_images: cfg.ocr_images,
            },
            watcher_stop.clone(),
        );

        let ws = OpenWorkspace {
            config: cfg,
            store_dir,
            index,
            watcher,
            watcher_stop,
        };
        self.workspaces.lock().unwrap_or_else(|e| e.into_inner()).push(ws);
        if save {
            self.save_configs();
        }
        Ok(())
    }

    pub fn remove_workspace(&self, workspace_id: &str) {
        self.workspaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|w| w.config.id != workspace_id);
        self.save_configs();
    }

    pub fn list_statuses(&self) -> Vec<WorkspaceStatus> {
        let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|w| {
                let manifest = Manifest::load(&w.store_dir.join("manifest.json"), &w.config.path);
                let skipped_items = manifest.skipped_entries();
                let ocr_pending = manifest.ocr_pending_paths().len();
                WorkspaceStatus {
                    id: w.config.id.clone(),
                    name: w.config.name.clone(),
                    path: w.config.path.clone(),
                    doc_count: w.index.doc_count(),
                    ocr_enabled: w.config.ocr_enabled,
                    ocr_images: w.config.ocr_images,
                    ocr_pending,
                    skipped: skipped_items.len().saturating_sub(ocr_pending),
                    active: w.config.active,
                }
            })
            .collect()
    }

    pub fn sync_workspace(
        &self,
        workspace_id: &str,
        cancel: &AtomicBool,
        on_progress: impl FnMut(crate::sync::SyncProgress),
    ) -> Result<SyncSummary, String> {
        let (path, store_dir, index, cfg) = {
            let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            let ws = guard
                .iter()
                .find(|w| w.config.id == workspace_id)
                .ok_or_else(|| format!("Workspace not found: {workspace_id}"))?;
            (
                PathBuf::from(&ws.config.path),
                ws.store_dir.clone(),
                ws.index.clone(),
                SyncConfig {
                    ocr_enabled: ws.config.ocr_enabled,
                    ocr_images: ws.config.ocr_images,
                },
            )
        };
        sync_folder_with_config(&path, &store_dir, &index, cancel, cfg, on_progress)
            .map_err(|e| e.to_string())
    }

    /// Run Pass 2 OS-native OCR over all queued scanned PDFs / enabled images in a workspace.
    pub fn run_ocr_pass(&self, workspace_id: &str) -> Result<usize, String> {
        let (path, store_dir, index, enabled) = {
            let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            let ws = guard
                .iter()
                .find(|w| w.config.id == workspace_id)
                .ok_or_else(|| format!("Workspace not found: {workspace_id}"))?;
            (
                PathBuf::from(&ws.config.path),
                ws.store_dir.clone(),
                ws.index.clone(),
                ws.config.ocr_enabled,
            )
        };
        if !enabled {
            return Ok(0);
        }

        let manifest = Manifest::load(&store_dir.join("manifest.json"), &path.to_string_lossy());
        let pending = manifest.ocr_pending_paths();
        let mut processed = 0usize;
        for rel in pending {
            if self.ocr_cancel.load(Ordering::Relaxed) {
                break;
            }
            let abs = path.join(&rel);
            let res = ocr_file(&abs);
            let _ = apply_ocr_result(&path, &store_dir, &index, &rel, res);
            processed += 1;
        }
        Ok(processed)
    }

    pub fn cancel_ocr(&self) {
        self.ocr_cancel.store(true, Ordering::Relaxed);
    }

    pub fn search_all(&self, workspace_filter: Option<&str>, opts: &SearchOptions) -> Result<SearchResult, IndexError> {
        let targets: Vec<(String, Arc<SearchIndex>)> = {
            let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|w| match workspace_filter {
                    Some(id) if !id.is_empty() => w.config.id == id,
                    _ => w.config.active,
                })
                .map(|w| (w.config.id.clone(), w.index.clone()))
                .collect()
        };

        if targets.is_empty() {
            return Ok(SearchResult {
                total: 0,
                hits: Vec::new(),
                facets: BTreeMap::new(),
                syntax_warning: None,
            });
        }

        if targets.len() == 1 {
            let (id, idx) = &targets[0];
            let mut res = idx.search_with_options(opts)?;
            for hit in &mut res.hits {
                hit.workspace_id = Some(id.clone());
            }
            return Ok(res);
        }

        let per_ws_opts = SearchOptions {
            limit: (opts.offset + opts.limit.max(50)).min(200),
            offset: 0,
            ..opts.clone()
        };

        let mut total = 0usize;
        let mut merged_facets: BTreeMap<String, usize> = BTreeMap::new();
        let mut merged_hits: Vec<SearchHit> = Vec::new();
        let mut warning: Option<String> = None;

        for (id, idx) in targets {
            let res = idx.search_with_options(&per_ws_opts)?;
            total += res.total;
            for (k, v) in res.facets {
                *merged_facets.entry(k).or_insert(0) += v;
            }
            if warning.is_none() {
                warning = res.syntax_warning;
            }
            for mut hit in res.hits {
                hit.workspace_id = Some(id.clone());
                merged_hits.push(hit);
            }
        }

        match opts.sort {
            SortBy::Relevance => merged_hits.sort_by(|a, b| b.score.total_cmp(&a.score)),
            SortBy::Newest => merged_hits.sort_by(|a, b| b.mtime_ns.cmp(&a.mtime_ns)),
            SortBy::Largest => merged_hits.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes)),
            SortBy::Name => merged_hits.sort_by(|a, b| a.filename.to_ascii_lowercase().cmp(&b.filename.to_ascii_lowercase())),
        }

        let limit = if opts.limit == 0 { 50 } else { opts.limit.min(200) };
        let hits = merged_hits.into_iter().skip(opts.offset).take(limit).collect();

        Ok(SearchResult {
            total,
            hits,
            facets: merged_facets,
            syntax_warning: warning,
        })
    }

    pub fn get_document(&self, workspace_id: Option<&str>, rel_path: &str) -> Result<Option<DocumentDetail>, IndexError> {
        let targets: Vec<Arc<SearchIndex>> = {
            let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|w| match workspace_id {
                    Some(id) if !id.is_empty() => w.config.id == id,
                    _ => true,
                })
                .map(|w| w.index.clone())
                .collect()
        };
        for idx in targets {
            if let Some(doc) = idx.get_document(rel_path)? {
                return Ok(Some(doc));
            }
        }
        Ok(None)
    }

    pub fn resolve_safe_file(&self, workspace_id: Option<&str>, rel_path: &str) -> Option<PathBuf> {
        if rel_path.trim().is_empty() {
            return None;
        }
        let roots: Vec<PathBuf> = {
            let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|w| match workspace_id {
                    Some(id) if !id.is_empty() => w.config.id == id,
                    _ => true,
                })
                .map(|w| PathBuf::from(&w.config.path))
                .collect()
        };
        for root in roots {
            let Ok(canon_root) = fs::canonicalize(&root) else {
                continue;
            };
            let cand = canon_root.join(rel_path);
            let Ok(canon_target) = fs::canonicalize(&cand) else {
                continue;
            };
            if canon_target.starts_with(&canon_root) && canon_target.is_file() {
                return Some(canon_target);
            }
        }
        None
    }

    pub fn preview_document(&self, workspace_id: Option<&str>, rel_path: &str) -> Result<Option<FilePreview>, String> {
        let Some(target) = self.resolve_safe_file(workspace_id, rel_path) else {
            return Ok(None);
        };
        render_file_preview(&target).map(Some)
    }

    pub fn skipped_files(&self, workspace_id: Option<&str>) -> Vec<SkippedFileInfo> {
        let guard = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for w in guard.iter() {
            if let Some(id) = workspace_id.filter(|s| !s.is_empty()) {
                if w.config.id != id {
                    continue;
                }
            }
            let m = Manifest::load(&w.store_dir.join("manifest.json"), &w.config.path);
            out.extend(m.skipped_entries());
        }
        out
    }
}

fn start_debounced_watcher(
    root: PathBuf,
    store_dir: PathBuf,
    index: Arc<SearchIndex>,
    config: SyncConfig,
    stop: Arc<AtomicBool>,
) -> Option<RecommendedWatcher> {
    let (tx, rx) = mpsc::channel::<PathBuf>();
    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        if let Ok(event) = res {
            for p in event.paths {
                let _ = tx.send(p);
            }
        }
    })
    .ok()?;

    if watcher.watch(&root, RecursiveMode::Recursive).is_err() {
        return None;
    }

    thread::spawn(move || {
        let mut dirty: HashSet<PathBuf> = HashSet::new();
        let mut last_event: Option<Instant> = None;

        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(150)) {
                Ok(path) => {
                    // Ignore internal VCS/build directories.
                    let skip = path.components().any(|c| {
                        let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
                        matches!(s.as_str(), ".git" | "node_modules" | "target" | "__pycache__")
                    });
                    if !skip {
                        dirty.insert(path);
                        last_event = Some(Instant::now());
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(t) = last_event {
                        if t.elapsed().as_millis() >= WATCH_DEBOUNCE_MS as u128 && !dirty.is_empty()
                        {
                            let batch: Vec<PathBuf> = dirty.drain().collect();
                            last_event = None;
                            for p in batch {
                                if stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                let _ = upsert_single_file(&root, &store_dir, &index, &p, config);
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    Some(watcher)
}
