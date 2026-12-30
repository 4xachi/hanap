"""Stdlib-only local HTTP/SSE server + chromeless Chromium app launcher for Hanap."""

from __future__ import annotations

import json
import mimetypes
import os
import queue
import shutil
import subprocess
import sys
import threading
import urllib.parse
import webbrowser
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from ui.config import (
    add_recent_folder,
    add_saved_search,
    default_config_path,
    load_config,
    remove_saved_search,
    save_config,
)
from ui.worker import HanapWorker, find_core_binary

WEB_INDEX_PATH = Path(__file__).resolve().parent / "web" / "index.html"
SSE_KEEPALIVE_SEC = 15.0
REQUEST_TIMEOUT_SEC = 10.0


def _open_in_os(path: str) -> None:
    if sys.platform == "win32":
        os.startfile(path)  # type: ignore[attr-defined]
    elif sys.platform == "darwin":
        subprocess.Popen(["open", path])
    else:
        subprocess.Popen(["xdg-open", path])


def _reveal_in_explorer(path: str) -> None:
    if sys.platform == "win32":
        subprocess.Popen(["explorer", f"/select,{os.path.normpath(path)}"])
    elif sys.platform == "darwin":
        subprocess.Popen(["open", "-R", path])
    else:
        subprocess.Popen(["xdg-open", str(Path(path).parent)])


def _pick_folder_dialog() -> str | None:
    """Run tkinter filedialog in a short-lived subprocess so Tcl stays on a main thread."""
    script = (
        "import tkinter as tk; from tkinter import filedialog; "
        "r = tk.Tk(); r.withdraw(); r.attributes('-topmost', True); "
        "p = filedialog.askdirectory(title='Choose a folder to search with Hanap'); "
        "r.destroy(); print(p, end='')"
    )
    creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0
    proc = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        creationflags=creationflags,
    )
    chosen = proc.stdout.strip()
    return os.path.normpath(chosen) if chosen else None


def find_app_browser() -> str | None:
    """Locate an installed Chromium-based browser for standalone chromeless `--app` mode."""
    if sys.platform == "win32":
        local = os.environ.get("LOCALAPPDATA", "")
        prog = os.environ.get("ProgramFiles", r"C:\Program Files")
        prog86 = os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")
        candidates = [
            Path(prog86) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
            Path(prog) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
            Path(local) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
            Path(prog) / "Google" / "Chrome" / "Application" / "chrome.exe",
            Path(prog86) / "Google" / "Chrome" / "Application" / "chrome.exe",
            Path(local) / "Google" / "Chrome" / "Application" / "chrome.exe",
            Path(prog) / "BraveSoftware" / "Brave-Browser" / "Application" / "brave.exe",
            Path(local) / "BraveSoftware" / "Brave-Browser" / "Application" / "brave.exe",
        ]
        for path in candidates:
            if path.is_file():
                return str(path)
    for name in ("microsoft-edge", "google-chrome", "chromium", "chromium-browser", "brave-browser"):
        found = shutil.which(name)
        if found:
            return found
    return None


def _webview_profile_dir() -> Path:
    base = default_config_path().parent
    return base / "webview-profile"


class WorkerBroker:
    """Multiplexes a single `HanapWorker` across HTTP request threads and SSE clients."""

    def __init__(self, worker: HanapWorker, config_path: Path | None = None) -> None:
        self.worker = worker
        self.config_path = config_path or default_config_path()
        self.config_data = load_config(self.config_path)

        self._lock = threading.Lock()
        self._pending: dict[int, tuple[threading.Event, dict[str, Any]]] = {}
        self._search_waiters: set[int] = set()
        self._subscribers: set[queue.Queue[dict[str, Any]]] = set()
        self._stop = threading.Event()

        self.current_folder: str | None = None
        self.doc_count: int = 0
        self.syncing: bool = False
        self.last_sync: dict[str, Any] | None = None
        self.last_progress: dict[str, Any] | None = None
        self.worker_error: str | None = None

        self._pump_thread: threading.Thread | None = None

    def start(self) -> None:
        binary = find_core_binary()
        if not self.worker.is_running:
            if self.worker._command and self.worker._command[0] == str(binary) and not binary.exists():
                self.worker_error = (
                    f"hanap-core binary not found at {binary}. "
                    "Run: cargo build --release --manifest-path core/Cargo.toml"
                )
            else:
                try:
                    self.worker.start()
                    self.worker_error = None
                except OSError as exc:
                    self.worker_error = f"Failed to start Hanap worker: {exc}"

        if self._pump_thread is None or not self._pump_thread.is_alive():
            self._stop.clear()
            self._pump_thread = threading.Thread(
                target=self._pump_loop,
                daemon=True,
                name="hanap-broker-pump",
            )
            self._pump_thread.start()

    def stop(self) -> None:
        self._stop.set()
        with self._lock:
            for ev, box in self._pending.values():
                box["msg"] = {
                    "type": "response",
                    "ok": False,
                    "error": {"code": "shutting_down", "message": "Server shutting down"},
                }
                ev.set()
            self._pending.clear()
            self._search_waiters.clear()
            for sub in list(self._subscribers):
                try:
                    sub.put_nowait({"type": "close"})
                except queue.Full:
                    pass
        self.worker.shutdown()
        if self._pump_thread is not None and self._pump_thread.is_alive():
            self._pump_thread.join(timeout=1.0)

    def _pump_loop(self) -> None:
        while not self._stop.is_set():
            try:
                msg = self.worker.events.get(timeout=0.1)
            except queue.Empty:
                continue

            mtype = msg.get("type")
            if mtype == "response":
                req_id = msg.get("id")
                with self._lock:
                    entry = self._pending.pop(req_id, None)
                    self._search_waiters.discard(req_id)
                if entry is not None:
                    ev, box = entry
                    box["msg"] = msg
                    ev.set()
            elif mtype == "event":
                event = msg.get("event")
                data = msg.get("data") or {}
                with self._lock:
                    if event == "index_progress":
                        self.syncing = True
                        self.last_progress = data
                    elif event == "index_done":
                        self.syncing = False
                        self.last_sync = data
                        self.last_progress = None
                        if "doc_count" in data:
                            self.doc_count = int(data["doc_count"])
                    elif event == "worker_exited":
                        self.syncing = False
                        self.worker_error = f"Hanap worker exited unexpectedly (code {data.get('returncode')})."
                self._broadcast(msg)

    def subscribe(self) -> queue.Queue[dict[str, Any]]:
        q: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=128)
        with self._lock:
            self._subscribers.add(q)
        return q

    def unsubscribe(self, q: queue.Queue[dict[str, Any]]) -> None:
        with self._lock:
            self._subscribers.discard(q)

    def _broadcast(self, msg: dict[str, Any]) -> None:
        with self._lock:
            subs = list(self._subscribers)
        for q in subs:
            try:
                q.put_nowait(msg)
            except queue.Full:
                try:
                    q.get_nowait()
                    q.put_nowait(msg)
                except (queue.Empty, queue.Full):
                    pass

    def _call(self, send_fn: Any, *, is_search: bool = False) -> dict[str, Any]:
        if not self.worker.is_running:
            return {
                "ok": False,
                "elapsed_ms": 0.0,
                "error": {"code": "worker_not_running", "message": self.worker_error or "Hanap worker is not running."},
            }

        ev = threading.Event()
        box: dict[str, Any] = {}
        with self._lock:
            if is_search:
                for old_id in list(self._search_waiters):
                    old_entry = self._pending.pop(old_id, None)
                    self._search_waiters.discard(old_id)
                    if old_entry is not None:
                        old_ev, old_box = old_entry
                        old_box["msg"] = {
                            "type": "response",
                            "id": old_id,
                            "ok": True,
                            "superseded": True,
                            "elapsed_ms": 0.0,
                            "data": {"total": 0, "hits": []},
                        }
                        old_ev.set()
            try:
                req_id = send_fn()
            except (OSError, RuntimeError) as exc:
                return {
                    "ok": False,
                    "elapsed_ms": 0.0,
                    "error": {"code": "worker_error", "message": str(exc)},
                }
            self._pending[req_id] = (ev, box)
            if is_search:
                self._search_waiters.add(req_id)

        if not ev.wait(timeout=REQUEST_TIMEOUT_SEC):
            with self._lock:
                self._pending.pop(req_id, None)
                self._search_waiters.discard(req_id)
            return {
                "ok": False,
                "elapsed_ms": 0.0,
                "error": {"code": "timeout", "message": "Worker request timed out."},
            }
        return box.get("msg", {"ok": False, "error": {"code": "empty", "message": "No response."}})

    def get_state(self) -> dict[str, Any]:
        with self._lock:
            return {
                "recent_folders": list(self.config_data.get("recent_folders", [])),
                "saved_searches": list(self.config_data.get("saved_searches", [])),
                "theme": self.config_data.get("theme", "system"),
                "current_folder": self.current_folder,
                "doc_count": self.doc_count,
                "syncing": self.syncing,
                "last_sync": self.last_sync,
                "last_progress": self.last_progress,
                "worker_running": self.worker.is_running,
                "worker_error": self.worker_error,
            }

    def open_folder(self, folder: str) -> dict[str, Any]:
        res = self._call(lambda: self.worker.open_folder(folder))
        if res.get("ok"):
            data = res.get("data") or {}
            canonical = str(data.get("path") or folder)
            with self._lock:
                self.current_folder = canonical
                self.doc_count = int(data.get("doc_count", 0))
                self.syncing = True
                self.last_progress = None
                add_recent_folder(self.config_data, canonical)
                try:
                    save_config(self.config_data, self.config_path)
                except OSError:
                    pass
                res["recent_folders"] = list(self.config_data["recent_folders"])
        return res

    def search(
        self,
        query: str,
        exts: list[str],
        limit: int,
        *,
        modified_days: int | None = None,
        mode: str = "normal",
        sort: str = "relevance",
        offset: int = 0,
    ) -> dict[str, Any]:
        if not query.strip():
            return {"ok": True, "elapsed_ms": 0.0, "data": {"total": 0, "hits": [], "facets": {}}}
        if not self.current_folder:
            return {"ok": True, "elapsed_ms": 0.0, "data": {"total": 0, "hits": [], "facets": {}}}
        return self._call(
            lambda: self.worker.search(
                query,
                exts=exts,
                limit=limit,
                modified_days=modified_days,
                mode=mode,
                sort=sort,
                offset=offset,
            ),
            is_search=True,
        )

    def skipped_files(self) -> dict[str, Any]:
        if not self.current_folder:
            return {"ok": True, "data": []}
        return self._call(self.worker.skipped_files)

    def get_document(self, rel_path: str) -> dict[str, Any]:
        if not rel_path.strip() or not self.current_folder:
            return {"ok": False, "error": {"code": "bad_request", "message": "Missing rel_path"}}
        return self._call(lambda: self.worker.get_document(rel_path))

    def preview_document(self, rel_path: str) -> dict[str, Any]:
        if not rel_path.strip() or not self.current_folder:
            return {"ok": False, "error": {"code": "bad_request", "message": "Missing rel_path"}}
        return self._call(lambda: self.worker.preview_document(rel_path))

    def update_saved_search(self, action: str, query: str, ext_filter: str = "All") -> dict[str, Any]:
        with self._lock:
            if action == "remove":
                remove_saved_search(self.config_data, query, ext_filter)
            else:
                add_saved_search(self.config_data, query, ext_filter)
            try:
                save_config(self.config_data, self.config_path)
            except OSError:
                pass
            return {"ok": True, "saved_searches": list(self.config_data.get("saved_searches", []))}

    def reindex(self) -> dict[str, Any]:
        res = self._call(self.worker.reindex)
        if res.get("ok"):
            with self._lock:
                self.syncing = True
        return res

    def cancel_index(self) -> dict[str, Any]:
        return self._call(self.worker.cancel_index)

    def restart_worker(self) -> dict[str, Any]:
        try:
            self.worker.restart()
            with self._lock:
                self.worker_error = None
                folder = self.current_folder
            if folder and Path(folder).is_dir():
                return self.open_folder(folder)
            return {"ok": True, "data": self.get_state()}
        except OSError as exc:
            with self._lock:
                self.worker_error = str(exc)
            return {"ok": False, "error": {"code": "restart_failed", "message": str(exc)}}

    def set_theme(self, theme: str) -> dict[str, Any]:
        if theme not in ("system", "light", "dark"):
            theme = "system"
        with self._lock:
            self.config_data["theme"] = theme
            try:
                save_config(self.config_data, self.config_path)
            except OSError:
                pass
        return {"ok": True, "theme": theme}


def _make_handler(broker: WorkerBroker) -> type[BaseHTTPRequestHandler]:
    class HanapHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return  # keep console clean

        def _send_json(self, payload: dict[str, Any], status: int = HTTPStatus.OK) -> None:
            body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _read_json(self) -> dict[str, Any]:
            length = int(self.headers.get("Content-Length", "0") or "0")
            if length <= 0:
                return {}
            raw = self.rfile.read(length)
            try:
                parsed = json.loads(raw.decode("utf-8"))
                return parsed if isinstance(parsed, dict) else {}
            except (UnicodeDecodeError, json.JSONDecodeError):
                return {}

        def do_GET(self) -> None:  # noqa: N802
            route = self.path.split("?", 1)[0]
            if route in ("/", "/index.html"):
                html = WEB_INDEX_PATH.read_bytes()
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(html)))
                self.end_headers()
                self.wfile.write(html)
                return

            if route == "/api/state":
                self._send_json(broker.get_state())
                return

            if route == "/api/raw-file":
                if not broker.current_folder:
                    self._send_json({"ok": False, "error": "no_folder"}, status=HTTPStatus.NOT_FOUND)
                    return
                qs = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
                rel = (qs.get("rel_path") or [""])[0]
                if not rel:
                    self._send_json({"ok": False, "error": "missing_rel_path"}, status=HTTPStatus.BAD_REQUEST)
                    return
                root = Path(broker.current_folder).resolve()
                target = (root / rel).resolve()
                if not target.is_relative_to(root) or not target.is_file():
                    self._send_json({"ok": False, "error": "not_found"}, status=HTTPStatus.NOT_FOUND)
                    return
                mime, _ = mimetypes.guess_type(str(target))
                total = target.stat().st_size
                range_hdr = (self.headers.get("Range") or "").strip()
                if range_hdr.startswith("bytes="):
                    spec = range_hdr[6:].split(",", 1)[0].strip()
                    if "-" in spec:
                        s_str, e_str = spec.split("-", 1)
                        try:
                            if not s_str:
                                suffix = int(e_str)
                                start = max(0, total - suffix)
                                end = max(0, total - 1)
                            else:
                                start = int(s_str)
                                end = min(total - 1, int(e_str)) if e_str else max(0, total - 1)
                            if total == 0 or start >= total or end < start:
                                self.send_response(HTTPStatus.REQUESTED_RANGE_NOT_SATISFIABLE)
                                self.send_header("Content-Range", f"bytes */{total}")
                                self.send_header("Content-Length", "0")
                                self.end_headers()
                                return
                            length = end - start + 1
                            with target.open("rb") as fh:
                                fh.seek(start)
                                chunk = fh.read(length)
                            self.send_response(HTTPStatus.PARTIAL_CONTENT)
                            self.send_header("Content-Type", mime or "application/octet-stream")
                            self.send_header("Content-Disposition", "inline")
                            self.send_header("Accept-Ranges", "bytes")
                            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
                            self.send_header("Cache-Control", "no-store")
                            self.send_header("Content-Length", str(len(chunk)))
                            self.end_headers()
                            self.wfile.write(chunk)
                            return
                        except ValueError:
                            pass
                data = target.read_bytes()
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", mime or "application/octet-stream")
                self.send_header("Content-Disposition", "inline")
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return

            if route == "/api/events":
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "keep-alive")
                self.end_headers()
                sub = broker.subscribe()
                try:
                    self.wfile.write(b": connected\n\n")
                    with broker._lock:
                        if broker.syncing and broker.last_progress:
                            snap = {"type": "event", "event": "index_progress", "data": broker.last_progress}
                        elif not broker.syncing and broker.last_sync:
                            snap = {"type": "event", "event": "index_done", "data": broker.last_sync}
                        else:
                            snap = None
                    if snap is not None:
                        self.wfile.write(f"data: {json.dumps(snap, ensure_ascii=False)}\n\n".encode("utf-8"))
                    self.wfile.flush()
                    while not broker._stop.is_set():
                        try:
                            msg = sub.get(timeout=SSE_KEEPALIVE_SEC)
                        except queue.Empty:
                            self.wfile.write(b": keepalive\n\n")
                            self.wfile.flush()
                            continue
                        if msg.get("type") == "close":
                            break
                        data = json.dumps(msg, ensure_ascii=False)
                        self.wfile.write(f"data: {data}\n\n".encode("utf-8"))
                        self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError):
                    pass
                finally:
                    broker.unsubscribe(sub)
                return

            self._send_json({"ok": False, "error": "not_found"}, status=HTTPStatus.NOT_FOUND)

        def do_POST(self) -> None:  # noqa: N802
            route = self.path.split("?", 1)[0]
            body = self._read_json()

            if route == "/api/pick-folder":
                self._send_json({"ok": True, "path": _pick_folder_dialog()})
                return
            if route == "/api/open-folder":
                folder = str(body.get("path", "")).strip()
                if not folder:
                    self._send_json({"ok": False, "error": {"code": "bad_request", "message": "Missing path"}}, status=400)
                    return
                self._send_json(broker.open_folder(folder))
                return
            if route == "/api/search":
                query = str(body.get("query", ""))
                exts = body.get("exts")
                ext_list = [str(e) for e in exts] if isinstance(exts, list) else []
                limit = int(body.get("limit", 200) or 200)
                raw_days = body.get("modified_days")
                modified_days = int(raw_days) if raw_days is not None else None
                mode = str(body.get("mode") or "normal")
                sort = str(body.get("sort") or "relevance")
                offset = int(body.get("offset", 0) or 0)
                self._send_json(
                    broker.search(
                        query,
                        ext_list,
                        limit,
                        modified_days=modified_days,
                        mode=mode,
                        sort=sort,
                        offset=offset,
                    )
                )
                return
            if route == "/api/skipped":
                self._send_json(broker.skipped_files())
                return
            if route == "/api/document":
                rel_path = str(body.get("rel_path", ""))
                self._send_json(broker.get_document(rel_path))
                return
            if route == "/api/preview":
                rel_path = str(body.get("rel_path", ""))
                self._send_json(broker.preview_document(rel_path))
                return
            if route == "/api/saved-searches":
                action = str(body.get("action", "add"))
                query = str(body.get("query", ""))
                ext_filter = str(body.get("filter", "All"))
                self._send_json(broker.update_saved_search(action, query, ext_filter))
                return
            if route == "/api/reindex":
                self._send_json(broker.reindex())
                return
            if route == "/api/cancel":
                self._send_json(broker.cancel_index())
                return
            if route == "/api/restart-worker":
                self._send_json(broker.restart_worker())
                return
            if route == "/api/theme":
                self._send_json(broker.set_theme(str(body.get("theme", "system"))))
                return
            if route == "/api/open-file":
                target = str(body.get("path", "")).strip()
                if not target or not Path(target).exists():
                    self._send_json({"ok": False, "error": "File does not exist"}, status=404)
                    return
                try:
                    _open_in_os(target)
                    self._send_json({"ok": True})
                except OSError as exc:
                    self._send_json({"ok": False, "error": str(exc)}, status=500)
                return
            if route == "/api/reveal-file":
                target = str(body.get("path", "")).strip()
                if not target or not Path(target).exists():
                    self._send_json({"ok": False, "error": "File does not exist"}, status=404)
                    return
                try:
                    _reveal_in_explorer(target)
                    self._send_json({"ok": True})
                except OSError as exc:
                    self._send_json({"ok": False, "error": str(exc)}, status=500)
                return

            self._send_json({"ok": False, "error": "not_found"}, status=HTTPStatus.NOT_FOUND)

    return HanapHandler


def start_server(
    *,
    worker: HanapWorker | None = None,
    config_path: Path | None = None,
    auto_open_recent: bool = False,
) -> tuple[ThreadingHTTPServer, WorkerBroker, str]:
    """Start Hanap's localhost HTTP/SSE server on an ephemeral port (test-friendly)."""
    broker = WorkerBroker(worker or HanapWorker(), config_path=config_path)
    broker.start()

    server = ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(broker))
    server.daemon_threads = True
    port = server.server_address[1]
    url = f"http://127.0.0.1:{port}/"

    threading.Thread(
        target=server.serve_forever,
        kwargs={"poll_interval": 0.2},
        daemon=True,
        name="hanap-http-server",
    ).start()

    if auto_open_recent and broker.worker.is_running:
        recent = broker.config_data.get("recent_folders", [])
        if recent and Path(recent[0]).is_dir():
            broker.open_folder(recent[0])

    return server, broker, url


def run_desktop_app() -> None:
    """Launch Hanap as a standalone chromeless desktop app window."""
    server, broker, url = start_server(auto_open_recent=True)
    browser = find_app_browser()
    browser_proc: subprocess.Popen[bytes] | None = None

    try:
        if browser:
            profile_dir = _webview_profile_dir()
            profile_dir.mkdir(parents=True, exist_ok=True)
            browser_proc = subprocess.Popen(
                [
                    browser,
                    f"--app={url}",
                    f"--user-data-dir={profile_dir}",
                    "--window-size=1200,780",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-extensions",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            browser_proc.wait()
        else:
            webbrowser.open(url)
            print(f"Hanap running at {url} — press Ctrl+C to quit.")
            threading.Event().wait()
    except KeyboardInterrupt:
        pass
    finally:
        if browser_proc is not None and browser_proc.poll() is None:
            browser_proc.terminate()
        broker.stop()
        server.shutdown()
        server.server_close()
