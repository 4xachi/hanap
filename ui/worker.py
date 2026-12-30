"""NDJSON stdio client for the persistent `hanap-core serve` Worker."""

from __future__ import annotations

import collections
import json
import os
import queue
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any


def find_core_binary() -> Path:
    env_override = os.environ.get("HANAP_CORE_BIN", "").strip()
    if env_override:
        return Path(env_override)
    repo_root = Path(__file__).resolve().parent.parent
    names = ("hanap.exe", "hanap-core.exe") if sys.platform == "win32" else ("hanap", "hanap-core")
    for profile in ("release", "debug"):
        for name in names:
            cand = repo_root / "core" / "target" / profile / name
            if cand.exists():
                return cand
    return repo_root / "core" / "target" / "release" / names[0]


class HanapWorker:
    """Thread-safe subprocess client communicating with `hanap-core serve` via NDJSON."""

    def __init__(self, command: list[str] | None = None, env: dict[str, str] | None = None) -> None:
        self._command = command if command is not None else [str(find_core_binary()), "serve"]
        self._env = env
        self._proc: subprocess.Popen[str] | None = None
        self._write_lock = threading.Lock()
        self._id_lock = threading.Lock()
        self._next_id = 1
        self._search_ids: set[int] = set()
        self._latest_search_id = 0
        self._closing = False
        self._stderr_tail: collections.deque[str] = collections.deque(maxlen=30)
        self.events: queue.Queue[dict[str, Any]] = queue.Queue()

    @property
    def is_running(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def start(self) -> None:
        if self.is_running:
            return
        self._closing = False
        self._stderr_tail.clear()
        with self._id_lock:
            self._search_ids.clear()
            self._latest_search_id = 0

        creationflags = 0
        if sys.platform == "win32":
            creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)

        merged_env = os.environ.copy()
        if self._env:
            merged_env.update(self._env)

        self._proc = subprocess.Popen(
            self._command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            env=merged_env,
            creationflags=creationflags,
        )
        proc = self._proc

        threading.Thread(
            target=self._stdout_reader,
            args=(proc,),
            daemon=True,
            name="hanap-stdout-reader",
        ).start()
        threading.Thread(
            target=self._stderr_reader,
            args=(proc,),
            daemon=True,
            name="hanap-stderr-reader",
        ).start()

    def restart(self) -> None:
        self.shutdown()
        self.start()

    def _stdout_reader(self, proc: subprocess.Popen[str]) -> None:
        assert proc.stdout is not None
        try:
            for line in proc.stdout:
                raw = line.strip()
                if not raw:
                    continue
                try:
                    msg = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                if not isinstance(msg, dict):
                    continue
                if self._is_stale_search_response(msg):
                    continue
                self.events.put(msg)
        except (OSError, ValueError):
            pass
        finally:
            rc = proc.poll()
            if rc is None:
                try:
                    rc = proc.wait(timeout=0.5)
                except subprocess.TimeoutExpired:
                    rc = None
            if not self._closing and self._proc is proc:
                self.events.put(
                    {
                        "type": "event",
                        "event": "worker_exited",
                        "data": {
                            "returncode": rc,
                            "stderr": "\n".join(self._stderr_tail),
                        },
                    }
                )

    def _stderr_reader(self, proc: subprocess.Popen[str]) -> None:
        assert proc.stderr is not None
        try:
            for line in proc.stderr:
                text = line.rstrip("\r\n")
                if text:
                    self._stderr_tail.append(text)
        except (OSError, ValueError):
            pass

    def _is_stale_search_response(self, msg: dict[str, Any]) -> bool:
        if msg.get("type") != "response":
            return False
        req_id = msg.get("id")
        if not isinstance(req_id, int):
            return False
        with self._id_lock:
            if req_id not in self._search_ids:
                return False
            self._search_ids.discard(req_id)
            return req_id < self._latest_search_id

    def _send(self, payload: dict[str, Any], *, is_search: bool = False) -> int:
        if not self.is_running:
            raise RuntimeError("Hanap worker is not running")
        assert self._proc is not None and self._proc.stdin is not None
        with self._id_lock:
            req_id = self._next_id
            self._next_id += 1
            if is_search:
                self._search_ids.add(req_id)
                self._latest_search_id = req_id
        payload["id"] = req_id
        line = json.dumps(payload, ensure_ascii=False) + "\n"
        with self._write_lock:
            self._proc.stdin.write(line)
            self._proc.stdin.flush()
        return req_id

    def open_folder(self, path: str) -> int:
        return self._send({"op": "open_folder", "path": path})

    def reindex(self) -> int:
        return self._send({"op": "reindex"})

    def search(
        self,
        query: str,
        exts: list[str] | None = None,
        limit: int = 50,
        *,
        modified_days: int | None = None,
        mode: str = "normal",
        sort: str = "relevance",
        offset: int = 0,
    ) -> int:
        payload: dict[str, Any] = {
            "op": "search",
            "query": query,
            "exts": list(exts or []),
            "mode": mode,
            "sort": sort,
            "limit": limit,
            "offset": offset,
        }
        if modified_days is not None:
            payload["modified_days"] = modified_days
        return self._send(payload, is_search=True)

    def skipped_files(self) -> int:
        return self._send({"op": "skipped_files"})

    def get_document(self, rel_path: str) -> int:
        return self._send({"op": "get_document", "rel_path": rel_path})

    def preview_document(self, rel_path: str) -> int:
        return self._send({"op": "preview_document", "rel_path": rel_path})

    def cancel_index(self) -> int:
        return self._send({"op": "cancel_index"})

    def stats(self) -> int:
        return self._send({"op": "stats"})

    def shutdown(self) -> None:
        self._closing = True
        proc = self._proc
        if proc is None:
            return
        if proc.poll() is None:
            try:
                self._send({"op": "shutdown"})
            except (OSError, RuntimeError):
                pass
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                proc.terminate()
                try:
                    proc.wait(timeout=1.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
        self._proc = None
