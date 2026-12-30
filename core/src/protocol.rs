use crate::index::{SearchIndex, SearchMode, SearchOptions, SortBy};
use crate::manifest::Manifest;
use crate::paths::{canonicalize_folder, folder_id, index_store_dir};
use crate::sync::sync_folder;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufWriter, Stdout, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    OpenFolder {
        id: u64,
        path: String,
    },
    Reindex {
        id: u64,
    },
    Search {
        id: u64,
        query: String,
        #[serde(default)]
        exts: Vec<String>,
        #[serde(default)]
        modified_days: Option<u64>,
        #[serde(default)]
        mode: SearchMode,
        #[serde(default)]
        sort: SortBy,
        #[serde(default)]
        limit: usize,
        #[serde(default)]
        offset: usize,
    },
    GetDocument {
        id: u64,
        rel_path: String,
    },
    PreviewDocument {
        id: u64,
        rel_path: String,
    },
    SkippedFiles {
        id: u64,
    },
    CancelIndex {
        id: u64,
    },
    Stats {
        id: u64,
    },
    Shutdown {
        id: u64,
    },
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

#[derive(Serialize)]
struct ResponseEnvelope<T: Serialize> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    id: u64,
    ok: bool,
    elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

#[derive(Serialize)]
struct EventEnvelope<T: Serialize> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    event: &'static str,
    data: T,
}

#[derive(Serialize)]
struct OpenFolderData {
    folder_id: String,
    path: String,
    doc_count: u64,
}

#[derive(Serialize)]
struct StatsData {
    folder_open: bool,
    folder_id: Option<String>,
    path: Option<String>,
    doc_count: u64,
    syncing: bool,
}

#[derive(Serialize)]
struct AckData {
    accepted: bool,
}

#[derive(Clone)]
struct OutputWriter {
    inner: Arc<Mutex<BufWriter<Stdout>>>,
}

impl OutputWriter {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BufWriter::new(io::stdout()))),
        }
    }

    fn write_json<T: Serialize>(&self, payload: &T) -> io::Result<()> {
        let mut line = serde_json::to_vec(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.write_all(&line)?;
        guard.flush()
    }

    fn send_ok<T: Serialize>(&self, id: u64, started: Instant, data: T) -> io::Result<()> {
        self.write_json(&ResponseEnvelope {
            msg_type: "response",
            id,
            ok: true,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            data: Some(data),
            error: None,
        })
    }

    fn send_err(
        &self,
        id: u64,
        started: Instant,
        code: &'static str,
        message: impl Into<String>,
    ) -> io::Result<()> {
        self.write_json(&ResponseEnvelope::<serde_json::Value> {
            msg_type: "response",
            id,
            ok: false,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            data: None,
            error: Some(ErrorBody {
                code,
                message: message.into(),
            }),
        })
    }

    fn send_event<T: Serialize>(&self, event: &'static str, data: T) {
        if let Err(err) = self.write_json(&EventEnvelope {
            msg_type: "event",
            event,
            data,
        }) {
            eprintln!("hanap-core: failed to emit event {event}: {err}");
        }
    }
}

struct ActiveSync {
    cancel: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ActiveSync {
    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct WorkerState {
    folder_path: Option<PathBuf>,
    folder_id: Option<String>,
    store_dir: Option<PathBuf>,
    index: Option<Arc<SearchIndex>>,
    active_sync: Option<ActiveSync>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            folder_path: None,
            folder_id: None,
            store_dir: None,
            index: None,
            active_sync: None,
        }
    }

    fn cancel_and_join(&mut self) {
        if let Some(mut sync) = self.active_sync.take() {
            sync.request_cancel();
            sync.join();
        }
    }

    fn is_syncing(&mut self) -> bool {
        if let Some(sync) = self.active_sync.as_mut() {
            if !sync.is_running() {
                sync.join();
                self.active_sync = None;
                return false;
            }
            return true;
        }
        false
    }

    fn spawn_sync(&mut self, out: OutputWriter) {
        let (Some(folder_path), Some(store_dir), Some(index)) = (
            self.folder_path.clone(),
            self.store_dir.clone(),
            self.index.clone(),
        ) else {
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let cancel_bg = cancel.clone();
        let running_bg = running.clone();

        let handle = thread::spawn(move || {
            let result = sync_folder(&folder_path, &store_dir, &index, &cancel_bg, |progress| {
                out.send_event("index_progress", progress);
            });
            running_bg.store(false, Ordering::Relaxed);
            match result {
                Ok(summary) => out.send_event("index_done", summary),
                Err(err) => out.send_event(
                    "index_done",
                    serde_json::json!({
                        "indexed": 0,
                        "updated": 0,
                        "deleted": 0,
                        "unchanged": 0,
                        "no_text": 0,
                        "skipped": 0,
                        "cancelled": true,
                        "elapsed_ms": 0.0,
                        "doc_count": index.doc_count(),
                        "error": err.to_string(),
                    }),
                ),
            }
        });

        self.active_sync = Some(ActiveSync {
            cancel,
            running,
            handle: Some(handle),
        });
    }
}

/// Run the persistent NDJSON Worker loop on stdin/stdout.
pub fn run_stdio_worker() -> io::Result<()> {
    let out = OutputWriter::new();
    let mut state = WorkerState::new();
    let stdin = io::stdin();

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(err) => {
                eprintln!("hanap-core: stdin read error: {err}");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let started = Instant::now();
        let req = match serde_json::from_str::<Request>(trimmed) {
            Ok(r) => r,
            Err(err) => {
                out.send_err(0, started, "bad_request", err.to_string())?;
                continue;
            }
        };

        match req {
            Request::OpenFolder { id, path } => {
                handle_open_folder(&mut state, &out, id, &path, started)?;
            }
            Request::Reindex { id } => {
                if state.index.is_none() {
                    out.send_err(id, started, "no_folder_open", "No folder is currently open")?;
                } else if state.is_syncing() {
                    out.send_err(id, started, "sync_already_running", "Sync is already running")?;
                } else {
                    state.spawn_sync(out.clone());
                    out.send_ok(id, started, AckData { accepted: true })?;
                }
            }
            Request::Search {
                id,
                query,
                exts,
                modified_days,
                mode,
                sort,
                limit,
                offset,
            } => {
                let Some(index) = state.index.as_ref() else {
                    out.send_err(id, started, "no_folder_open", "No folder is currently open")?;
                    continue;
                };
                let opts = SearchOptions {
                    query,
                    exts,
                    modified_days,
                    mode,
                    sort,
                    limit,
                    offset,
                    ..Default::default()
                };
                match index.search_with_options(&opts) {
                    Ok(result) => out.send_ok(id, started, result)?,
                    Err(err) => out.send_err(id, started, "index_error", err.to_string())?,
                }
            }
            Request::GetDocument { id, rel_path } => {
                let Some(index) = state.index.as_ref() else {
                    out.send_err(id, started, "no_folder_open", "No folder is currently open")?;
                    continue;
                };
                match index.get_document(&rel_path) {
                    Ok(Some(doc)) => out.send_ok(id, started, doc)?,
                    Ok(None) => out.send_err(
                        id,
                        started,
                        "not_found",
                        format!("Document not found: {rel_path}"),
                    )?,
                    Err(err) => out.send_err(id, started, "index_error", err.to_string())?,
                }
            }
            Request::PreviewDocument { id, rel_path } => {
                let Some(root) = state.folder_path.as_ref() else {
                    out.send_err(id, started, "no_folder_open", "No folder is currently open")?;
                    continue;
                };
                let (Ok(canon_root), Ok(canon_target)) = (
                    std::fs::canonicalize(root),
                    std::fs::canonicalize(root.join(&rel_path)),
                ) else {
                    out.send_err(id, started, "not_found", format!("File not found: {rel_path}"))?;
                    continue;
                };
                if !canon_target.starts_with(&canon_root) || !canon_target.is_file() {
                    out.send_err(id, started, "not_found", format!("File not found: {rel_path}"))?;
                    continue;
                }
                match crate::preview::render_file_preview(&canon_target) {
                    Ok(preview) => out.send_ok(id, started, preview)?,
                    Err(msg) => out.send_err(id, started, "preview_error", msg)?,
                }
            }
            Request::SkippedFiles { id } => {
                let (Some(store_dir), Some(folder_path)) = (&state.store_dir, &state.folder_path) else {
                    out.send_err(id, started, "no_folder_open", "No folder is currently open")?;
                    continue;
                };
                let manifest = Manifest::load(&store_dir.join("manifest.json"), &folder_path.to_string_lossy());
                out.send_ok(id, started, manifest.skipped_entries())?;
            }
            Request::CancelIndex { id } => {
                if let Some(sync) = state.active_sync.as_ref() {
                    sync.request_cancel();
                }
                out.send_ok(id, started, AckData { accepted: true })?;
            }
            Request::Stats { id } => {
                let syncing = state.is_syncing();
                let doc_count = state.index.as_ref().map(|i| i.doc_count()).unwrap_or(0);
                out.send_ok(
                    id,
                    started,
                    StatsData {
                        folder_open: state.index.is_some(),
                        folder_id: state.folder_id.clone(),
                        path: state
                            .folder_path
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                        doc_count,
                        syncing,
                    },
                )?;
            }
            Request::Shutdown { id } => {
                state.cancel_and_join();
                out.send_ok(id, started, AckData { accepted: true })?;
                return Ok(());
            }
        }
    }

    state.cancel_and_join();
    Ok(())
}

fn handle_open_folder(
    state: &mut WorkerState,
    out: &OutputWriter,
    id: u64,
    raw_path: &str,
    started: Instant,
) -> io::Result<()> {
    let target = Path::new(raw_path);
    if !target.exists() {
        return out.send_err(
            id,
            started,
            "folder_not_found",
            format!("Folder does not exist: {raw_path}"),
        );
    }
    if !target.is_dir() {
        return out.send_err(
            id,
            started,
            "not_a_directory",
            format!("Path is not a directory: {raw_path}"),
        );
    }

    let canonical = match canonicalize_folder(target) {
        Ok(p) => p,
        Err(err) => return out.send_err(id, started, "io_error", err.to_string()),
    };

    state.cancel_and_join();
    state.index = None;

    let fid = folder_id(&canonical);
    let store_dir = index_store_dir(&canonical);
    let index = match SearchIndex::open_or_create(&store_dir) {
        Ok(idx) => Arc::new(idx),
        Err(err) => return out.send_err(id, started, "index_error", err.to_string()),
    };
    let doc_count = index.doc_count();

    state.folder_path = Some(canonical.clone());
    state.folder_id = Some(fid.clone());
    state.store_dir = Some(store_dir);
    state.index = Some(index);

    out.send_ok(
        id,
        started,
        OpenFolderData {
            folder_id: fid,
            path: canonical.to_string_lossy().into_owned(),
            doc_count,
        },
    )?;
    state.spawn_sync(out.clone());
    Ok(())
}
