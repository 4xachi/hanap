use crate::index::{SearchMode, SearchOptions, SortBy};
use crate::paths::default_index_base_dir;
use crate::workspace::WorkspaceManager;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::http::{header::CONTENT_TYPE, Response};
use wry::{DragDropEvent, WebViewBuilder};

const EMBEDDED_UI_HTML: &str = include_str!("../../ui/web/index.html");

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedSearch {
    query: String,
    filter: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GuiConfig {
    #[serde(default = "default_theme")]
    theme: String,
    #[serde(default)]
    saved_searches: Vec<SavedSearch>,
}

fn default_theme() -> String {
    "system".into()
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            saved_searches: Vec::new(),
        }
    }
}

#[derive(Debug)]
enum UserEvent {
    EvalJs(String),
    ToggleVisible,
    OpenDroppedFolder(PathBuf),
}

fn gui_config_path() -> PathBuf {
    default_index_base_dir().join("gui_config.json")
}

fn load_gui_config() -> GuiConfig {
    fs::read_to_string(gui_config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_gui_config(cfg: &GuiConfig) {
    let p = gui_config_path();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(cfg) {
        let tmp = p.with_extension("json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(tmp, p);
        }
    }
}

fn open_in_os(path: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", path])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

fn reveal_in_os(path: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.replace('/', "\\")))
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", path])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let parent = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
        std::process::Command::new("xdg-open")
            .arg(parent)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(windows)]
fn set_windows_titlebar_dark(window: &tao::window::Window, dark: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};

    let hwnd = HWND(window.hwnd() as *mut _);
    let val: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &val as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// Launch Hanap's single-binary native WebView2/WKWebView desktop workbench.
/// Zero Python runtime, zero external browser dependency, zero open localhost port!
pub fn run_gui() -> Result<(), String> {
    let mgr = Arc::new(WorkspaceManager::open_default());
    let cfg = Arc::new(Mutex::new(load_gui_config()));
    let sync_cancel = Arc::new(AtomicBool::new(false));
    let syncing = Arc::new(AtomicBool::new(false));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Hanap")
        .with_inner_size(LogicalSize::new(1240.0, 790.0))
        .with_min_inner_size(LogicalSize::new(780.0, 480.0))
        .build(&event_loop)
        .map_err(|e| e.to_string())?;

    // Register Alt+Space global summon/hide hotkey (best effort).
    let _hk_manager = GlobalHotKeyManager::new().ok();
    let hk_id = _hk_manager.as_ref().and_then(|hm| {
        let hk = HotKey::new(Some(Modifiers::ALT), Code::Space);
        hm.register(hk).ok().map(|_| hk.id())
    });
    let hk_proxy = proxy.clone();
    thread::spawn(move || {
        let rx = GlobalHotKeyEvent::receiver();
        while let Ok(ev) = rx.recv() {
            if hk_id == Some(ev.id) && ev.state == HotKeyState::Pressed {
                let _ = hk_proxy.send_event(UserEvent::ToggleVisible);
            }
        }
    });

    let mgr_proto = mgr.clone();
    let mgr_ipc = mgr.clone();
    let cfg_ipc = cfg.clone();
    let cancel_ipc = sync_cancel.clone();
    let syncing_ipc = syncing.clone();
    let proxy_ipc = proxy.clone();
    let proxy_drop = proxy.clone();

    let webview = WebViewBuilder::new()
        .with_custom_protocol("hanap".into(), move |_id, request| {
            let path = request.uri().path();
            if path == "/" || path == "/index.html" {
                Response::builder()
                    .header(CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(EMBEDDED_UI_HTML.as_bytes().to_vec().into())
                    .unwrap()
            } else if path == "/api/raw-file" {
                let query = request.uri().query().unwrap_or("");
                let rel_path = query_param(query, "rel_path").unwrap_or_default();
                let ws_id = query_param(query, "workspace_id");
                let range_hdr = request
                    .headers()
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                if let Some(target) = mgr_proto.resolve_safe_file(ws_id.as_deref(), &rel_path) {
                    if let Some(resp) = serve_file_with_range(&target, range_hdr.as_deref()) {
                        return resp;
                    }
                }
                Response::builder()
                    .status(404)
                    .body(b"Not Found".to_vec().into())
                    .unwrap()
            } else {
                Response::builder()
                    .status(404)
                    .body(b"Not Found".to_vec().into())
                    .unwrap()
            }
        })
        .with_ipc_handler(move |msg| {
            let Ok(req) = serde_json::from_str::<Value>(msg.body()) else {
                return;
            };
            let req_id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
            let route = req
                .get("route")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let body = req.get("body").cloned().unwrap_or_else(|| json!({}));

            let mgr_t = mgr_ipc.clone();
            let cfg_t = cfg_ipc.clone();
            let cancel_t = cancel_ipc.clone();
            let syncing_t = syncing_ipc.clone();
            let proxy_t = proxy_ipc.clone();

            thread::spawn(move || {
                let reply = dispatch_ipc(&mgr_t, &cfg_t, &cancel_t, &syncing_t, &proxy_t, &route, &body);
                let js = format!(
                    "window.__hanapResolve && window.__hanapResolve({req_id}, {});",
                    serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into())
                );
                let _ = proxy_t.send_event(UserEvent::EvalJs(js));
            });
        })
        .with_drag_drop_handler(move |ev| {
            if let DragDropEvent::Drop { paths, .. } = ev {
                for p in paths {
                    if p.is_dir() {
                        let _ = proxy_drop.send_event(UserEvent::OpenDroppedFolder(p));
                        break;
                    }
                }
            }
            true
        })
        .with_url("hanap://localhost/")
        .build(&window)
        .map_err(|e| e.to_string())?;

    let mut visible = true;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                #[cfg(windows)]
                {
                    let dark = cfg.lock().map(|c| c.theme == "dark").unwrap_or(false);
                    set_windows_titlebar_dark(&window, dark);
                }
            }
            Event::UserEvent(UserEvent::EvalJs(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UserEvent::ToggleVisible) => {
                visible = !visible;
                window.set_visible(visible);
                if visible {
                    window.set_focus();
                }
            }
            Event::UserEvent(UserEvent::OpenDroppedFolder(path)) => {
                if let Ok(ws) = mgr.add_folder(&path, true, false) {
                    spawn_workspace_sync(mgr.clone(), ws.id, sync_cancel.clone(), syncing.clone(), proxy.clone());
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                sync_cancel.store(true, Ordering::Relaxed);
                mgr.cancel_ocr();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

fn spawn_workspace_sync(
    mgr: Arc<WorkspaceManager>,
    ws_id: String,
    cancel: Arc<AtomicBool>,
    syncing: Arc<AtomicBool>,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
) {
    cancel.store(false, Ordering::Relaxed);
    syncing.store(true, Ordering::Relaxed);
    thread::spawn(move || {
        let proxy_p = proxy.clone();
        let res = mgr.sync_workspace(&ws_id, &cancel, |progress| {
            let js = format!(
                "window.__hanapEvent && window.__hanapEvent('index_progress', {});",
                serde_json::to_string(&progress).unwrap_or_else(|_| "{}".into())
            );
            let _ = proxy_p.send_event(UserEvent::EvalJs(js));
        });
        syncing.store(false, Ordering::Relaxed);
        match res {
            Ok(summary) => {
                let js = format!(
                    "window.__hanapEvent && window.__hanapEvent('index_done', {});",
                    serde_json::to_string(&summary).unwrap_or_else(|_| "{}".into())
                );
                let _ = proxy.send_event(UserEvent::EvalJs(js));
                // Quietly run Pass 2 OS-native OCR in the background!
                if !cancel.load(Ordering::Relaxed) && summary.ocr_pending > 0 {
                    let _ = mgr.run_ocr_pass(&ws_id);
                }
            }
            Err(err) => {
                let js = format!(
                    "window.__hanapEvent && window.__hanapEvent('index_done', {});",
                    json!({"cancelled": true, "doc_count": 0, "error": err})
                );
                let _ = proxy.send_event(UserEvent::EvalJs(js));
            }
        }
    });
}

fn dispatch_ipc(
    mgr: &Arc<WorkspaceManager>,
    cfg: &Arc<Mutex<GuiConfig>>,
    cancel: &Arc<AtomicBool>,
    syncing: &Arc<AtomicBool>,
    proxy: &tao::event_loop::EventLoopProxy<UserEvent>,
    route: &str,
    body: &Value,
) -> Value {
    match route {
        "/api/state" => {
            let c = cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let statuses = mgr.list_statuses();
            let total_docs: u64 = statuses.iter().map(|s| s.doc_count).sum();
            let recent: Vec<String> = statuses.iter().map(|s| s.path.clone()).collect();
            json!({
                "recent_folders": recent,
                "workspaces": statuses,
                "saved_searches": c.saved_searches,
                "theme": c.theme,
                "current_folder": statuses.first().map(|s| s.path.clone()),
                "doc_count": total_docs,
                "syncing": syncing.load(Ordering::Relaxed),
                "worker_running": true,
            })
        }
        "/api/pick-folder" => {
            let picked = rfd::FileDialog::new().pick_folder();
            json!({"ok": true, "path": picked.map(|p| p.to_string_lossy().into_owned())})
        }
        "/api/open-folder" => {
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            match mgr.add_folder(Path::new(path), true, false) {
                Ok(ws) => {
                    let statuses = mgr.list_statuses();
                    let recent: Vec<String> = statuses.iter().map(|s| s.path.clone()).collect();
                    let docs: u64 = statuses.iter().map(|s| s.doc_count).sum();
                    spawn_workspace_sync(mgr.clone(), ws.id.clone(), cancel.clone(), syncing.clone(), proxy.clone());
                    json!({"ok": true, "data": {"path": ws.path, "folder_id": ws.id, "doc_count": docs}, "recent_folders": recent, "workspaces": statuses})
                }
                Err(e) => json!({"ok": false, "error": {"code": "open_error", "message": e}}),
            }
        }
        "/api/search" => {
            let query = body.get("query").and_then(Value::as_str).unwrap_or("").to_owned();
            let exts: Vec<String> = body
                .get("exts")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            let modified_days = body.get("modified_days").and_then(Value::as_u64);
            let mode = match body.get("mode").and_then(Value::as_str) {
                Some("fuzzy") => SearchMode::Fuzzy,
                Some("regex") => SearchMode::Regex,
                _ => SearchMode::Normal,
            };
            let sort = match body.get("sort").and_then(Value::as_str) {
                Some("newest") => SortBy::Newest,
                Some("largest") => SortBy::Largest,
                Some("name") => SortBy::Name,
                _ => SortBy::Relevance,
            };
            let limit = body.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            let offset = body.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let ws_filter = body.get("workspace_id").and_then(Value::as_str);

            let t0 = Instant::now();
            match mgr.search_all(
                ws_filter,
                &SearchOptions {
                    query,
                    exts,
                    modified_days,
                    mode,
                    sort,
                    limit,
                    offset,
                    ..Default::default()
                },
            ) {
                Ok(res) => json!({
                    "ok": true,
                    "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0,
                    "data": res
                }),
                Err(e) => json!({"ok": false, "error": {"code": "index_error", "message": e.to_string()}}),
            }
        }
        "/api/document" => {
            let rel = body.get("rel_path").and_then(Value::as_str).unwrap_or("");
            let ws = body.get("workspace_id").and_then(Value::as_str);
            match mgr.get_document(ws, rel) {
                Ok(Some(doc)) => json!({"ok": true, "data": doc}),
                Ok(None) => json!({"ok": false, "error": {"code": "not_found", "message": "Document not found"}}),
                Err(e) => json!({"ok": false, "error": {"code": "index_error", "message": e.to_string()}}),
            }
        }
        "/api/preview" => {
            let rel = body.get("rel_path").and_then(Value::as_str).unwrap_or("");
            let ws = body.get("workspace_id").and_then(Value::as_str);
            match mgr.preview_document(ws, rel) {
                Ok(Some(preview)) => json!({"ok": true, "data": preview}),
                Ok(None) => json!({"ok": false, "error": {"code": "not_found", "message": "Document not found"}}),
                Err(e) => json!({"ok": false, "error": {"code": "preview_error", "message": e}}),
            }
        }
        "/api/skipped" => {
            let ws = body.get("workspace_id").and_then(Value::as_str);
            json!({"ok": true, "data": mgr.skipped_files(ws)})
        }
        "/api/reindex" => {
            let statuses = mgr.list_statuses();
            if let Some(first) = statuses.first() {
                spawn_workspace_sync(mgr.clone(), first.id.clone(), cancel.clone(), syncing.clone(), proxy.clone());
            }
            json!({"ok": true})
        }
        "/api/cancel" => {
            cancel.store(true, Ordering::Relaxed);
            mgr.cancel_ocr();
            json!({"ok": true})
        }
        "/api/theme" => {
            let theme = body.get("theme").and_then(Value::as_str).unwrap_or("system").to_owned();
            let mut c = cfg.lock().unwrap_or_else(|e| e.into_inner());
            c.theme = theme.clone();
            save_gui_config(&c);
            json!({"ok": true, "theme": theme})
        }
        "/api/saved-searches" => {
            let action = body.get("action").and_then(Value::as_str).unwrap_or("add");
            let query = body.get("query").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let filter = body.get("filter").and_then(Value::as_str).unwrap_or("All").to_owned();
            let mut c = cfg.lock().unwrap_or_else(|e| e.into_inner());
            if !query.is_empty() {
                c.saved_searches.retain(|s| !(s.query.eq_ignore_ascii_case(&query) && s.filter == filter));
                if action != "remove" {
                    c.saved_searches.insert(0, SavedSearch { query, filter });
                    c.saved_searches.truncate(12);
                }
                save_gui_config(&c);
            }
            json!({"ok": true, "saved_searches": c.saved_searches})
        }
        "/api/open-file" => {
            let p = body.get("path").and_then(Value::as_str).unwrap_or("");
            match open_in_os(p) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "/api/reveal-file" => {
            let p = body.get("path").and_then(Value::as_str).unwrap_or("");
            match reveal_in_os(p) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        _ => json!({"ok": false, "error": "not_found"}),
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn raw_mime_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("gif") => "image/gif",
        Some("tif") | Some("tiff") => "image/tiff",
        _ => "application/octet-stream",
    }
}

fn serve_file_with_range(path: &Path, range_hdr: Option<&str>) -> Option<Response<std::borrow::Cow<'static, [u8]>>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let total = file.metadata().ok()?.len();
    let mime = raw_mime_for_path(path);

    if let Some(raw) = range_hdr.and_then(|h| h.strip_prefix("bytes=")) {
        let first = raw.split(',').next()?.trim();
        let (start_s, end_s) = first.split_once('-')?;
        let (start, end) = if start_s.is_empty() {
            let suffix = end_s.parse::<u64>().ok()?;
            (total.saturating_sub(suffix), total.saturating_sub(1))
        } else {
            let s = start_s.parse::<u64>().ok()?;
            let e = if end_s.is_empty() {
                total.saturating_sub(1)
            } else {
                end_s.parse::<u64>().ok()?.min(total.saturating_sub(1))
            };
            (s, e)
        };
        if total == 0 || start >= total || end < start {
            return Response::builder()
                .status(416)
                .header("Content-Range", format!("bytes */{total}"))
                .body(std::borrow::Cow::Owned(Vec::new()))
                .ok();
        }
        let len = end - start + 1;
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; len as usize];
        file.read_exact(&mut buf).ok()?;
        return Response::builder()
            .status(206)
            .header(CONTENT_TYPE, mime)
            .header("Content-Disposition", "inline")
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", format!("bytes {start}-{end}/{total}"))
            .header("Content-Length", len.to_string())
            .body(std::borrow::Cow::Owned(buf))
            .ok();
    }

    let mut buf = Vec::with_capacity(total as usize);
    file.read_to_end(&mut buf).ok()?;
    Response::builder()
        .status(200)
        .header(CONTENT_TYPE, mime)
        .header("Content-Disposition", "inline")
        .header("Accept-Ranges", "bytes")
        .header("Content-Length", total.to_string())
        .body(std::borrow::Cow::Owned(buf))
        .ok()
}
