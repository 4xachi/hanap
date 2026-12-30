"""Unit and integration tests for `ui.worker` and `ui.config`."""

from __future__ import annotations

import json
import os
import queue
import re
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

from ui.config import MAX_RECENT_FOLDERS, add_recent_folder, load_config, save_config
from ui.server import start_server
from ui.theme import DARK, LIGHT, ext_pill_colors, format_file_size, resolve_theme
from ui.worker import HanapWorker, find_core_binary

FAKE_WORKER = str(Path(__file__).resolve().parent / "fake_worker.py")


def wait_event(q: queue.Queue, timeout: float = 3.0) -> dict:
    return q.get(timeout=timeout)


class TestConfig(unittest.TestCase):
    def test_recent_folders_dedup_order_cap_and_persistence(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cfg_path = Path(td) / "config.json"
            cfg = load_config(cfg_path)
            self.assertEqual(cfg["recent_folders"], [])

            for i in range(MAX_RECENT_FOLDERS + 3):
                add_recent_folder(cfg, f"C:\\Docs\\Folder{i}")

            self.assertEqual(len(cfg["recent_folders"]), MAX_RECENT_FOLDERS)
            self.assertEqual(cfg["recent_folders"][0], f"C:\\Docs\\Folder{MAX_RECENT_FOLDERS + 2}")

            dup = f"C:\\Docs\\Folder{MAX_RECENT_FOLDERS}"
            add_recent_folder(cfg, dup.lower() if sys.platform == "win32" else dup)
            self.assertEqual(len(cfg["recent_folders"]), MAX_RECENT_FOLDERS)
            self.assertEqual(cfg["recent_folders"][0].lower(), dup.lower())

            save_config(cfg, cfg_path)
            reloaded = load_config(cfg_path)
            self.assertEqual(reloaded["recent_folders"], cfg["recent_folders"])
            self.assertEqual(reloaded["theme"], "system")

            # Valid theme values persist; invalid values fall back to "system".
            for valid in ("light", "dark", "system"):
                reloaded["theme"] = valid
                save_config(reloaded, cfg_path)
                self.assertEqual(load_config(cfg_path)["theme"], valid)

            cfg_path.write_text(json.dumps({"theme": "neon-invalid"}), encoding="utf-8")
            self.assertEqual(load_config(cfg_path)["theme"], "system")


class TestTheme(unittest.TestCase):
    def test_light_and_dark_palettes_match_keys_and_hex_values(self) -> None:
        self.assertEqual(set(LIGHT.keys()), set(DARK.keys()))
        self.assertEqual(set(LIGHT["ext_pills"].keys()), set(DARK["ext_pills"].keys()))
        hex_re = re.compile(r"^#[0-9A-Fa-f]{6}$")
        for name, palette in (("light", LIGHT), ("dark", DARK)):
            for key, val in palette.items():
                if key == "ext_pills":
                    for ext, (bg, fg) in val.items():
                        self.assertRegex(bg, hex_re, f"{name}.ext_pills.{ext}.bg")
                        self.assertRegex(fg, hex_re, f"{name}.ext_pills.{ext}.fg")
                else:
                    self.assertRegex(val, hex_re, f"{name}.{key}")

    def test_resolve_theme_and_format_file_size(self) -> None:
        mode, pal = resolve_theme("dark")
        self.assertEqual(mode, "dark")
        self.assertIs(pal, DARK)
        mode, pal = resolve_theme("light")
        self.assertEqual(mode, "light")
        self.assertIs(pal, LIGHT)
        self.assertEqual(ext_pill_colors(LIGHT, "pdf"), LIGHT["ext_pills"]["pdf"])
        self.assertEqual(ext_pill_colors(DARK, "md"), DARK["ext_pills"]["default"])

        self.assertEqual(format_file_size(0), "0 B")
        self.assertEqual(format_file_size(512), "512 B")
        self.assertEqual(format_file_size(2048), "2.0 KB")
        self.assertEqual(format_file_size(250 * 1024), "250 KB")
        self.assertEqual(format_file_size(3 * 1024 * 1024), "3.0 MB")


class TestAppServer(unittest.TestCase):
    def test_serves_ui_indexes_folder_searches_and_persists_theme(self) -> None:
        binary = find_core_binary()
        if not binary.exists():
            self.skipTest(f"core binary not built at {binary}")

        with tempfile.TemporaryDirectory() as docs_dir, tempfile.TemporaryDirectory() as idx_dir, tempfile.TemporaryDirectory() as cfg_dir:
            (Path(docs_dir) / "contract.txt").write_text(
                "Premium Apple-style Hanap search finds <script>&clauses fast.",
                encoding="utf-8",
            )
            worker = HanapWorker(
                command=[str(binary), "serve"],
                env={**os.environ, "HANAP_INDEX_BASE": idx_dir},
            )
            cfg_path = Path(cfg_dir) / "config.json"
            server, broker, url = start_server(worker=worker, config_path=cfg_path)
            try:
                with urllib.request.urlopen(url, timeout=3.0) as resp:
                    self.assertEqual(resp.status, 200)
                    html = resp.read().decode("utf-8")
                    self.assertIn("<title>Hanap</title>", html)

                def post_json(route: str, payload: dict) -> dict:
                    req = urllib.request.Request(
                        url.rstrip("/") + route,
                        data=json.dumps(payload).encode("utf-8"),
                        headers={"Content-Type": "application/json"},
                        method="POST",
                    )
                    with urllib.request.urlopen(req, timeout=5.0) as r:
                        return json.loads(r.read().decode("utf-8"))

                opened = post_json("/api/open-folder", {"path": docs_dir})
                self.assertTrue(opened["ok"])

                # Wait briefly for background Sync to finish.
                deadline = time.time() + 5.0
                while broker.syncing and time.time() < deadline:
                    time.sleep(0.02)
                self.assertFalse(broker.syncing)

                found = post_json("/api/search", {"query": "clauses", "exts": ["txt"], "limit": 20})
                self.assertTrue(found["ok"])
                self.assertEqual(found["data"]["total"], 1)
                self.assertEqual(found["data"]["hits"][0]["filename"], "contract.txt")

                fuzzy = post_json(
                    "/api/search",
                    {
                        "query": "clausse",
                        "exts": ["txt"],
                        "mode": "fuzzy",
                        "sort": "newest",
                        "modified_days": 30,
                        "offset": 0,
                        "limit": 20,
                    },
                )
                self.assertTrue(fuzzy["ok"])
                self.assertEqual(fuzzy["data"]["total"], 1)

                skipped = post_json("/api/skipped", {})
                self.assertTrue(skipped["ok"])
                self.assertIsInstance(skipped["data"], list)

                prev = post_json("/api/preview", {"rel_path": "contract.txt"})
                self.assertTrue(prev["ok"])
                self.assertEqual(prev["data"]["kind"], "text")

                with urllib.request.urlopen(url.rstrip("/") + "/api/raw-file?rel_path=contract.txt", timeout=3.0) as r:
                    self.assertEqual(r.status, 200)
                    self.assertEqual(r.headers.get("Accept-Ranges"), "bytes")
                    self.assertIn(b"clauses", r.read())

                range_req = urllib.request.Request(
                    url.rstrip("/") + "/api/raw-file?rel_path=contract.txt",
                    headers={"Range": "bytes=0-6"},
                )
                with urllib.request.urlopen(range_req, timeout=3.0) as r:
                    self.assertEqual(r.status, 206)
                    self.assertEqual(r.read(), b"Premium")
                    self.assertTrue(r.headers.get("Content-Range", "").startswith("bytes 0-6/"))

                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(url.rstrip("/") + "/api/raw-file?rel_path=../secret.txt", timeout=3.0)
                self.assertEqual(ctx.exception.code, 404)

                doc = post_json("/api/document", {"rel_path": "contract.txt"})
                self.assertTrue(doc["ok"])
                self.assertIn("<script>&clauses", doc["data"]["body"])

                pinned = post_json("/api/saved-searches", {"action": "add", "query": "clauses", "filter": "TXT"})
                self.assertTrue(pinned["ok"])
                self.assertEqual(pinned["saved_searches"], [{"query": "clauses", "filter": "TXT"}])
                self.assertEqual(load_config(cfg_path)["saved_searches"], [{"query": "clauses", "filter": "TXT"}])

                removed = post_json("/api/saved-searches", {"action": "remove", "query": "clauses", "filter": "TXT"})
                self.assertTrue(removed["ok"])
                self.assertEqual(removed["saved_searches"], [])

                themed = post_json("/api/theme", {"theme": "dark"})
                self.assertTrue(themed["ok"])
                self.assertEqual(load_config(cfg_path)["theme"], "dark")
            finally:
                broker.stop()
                server.shutdown()
                server.server_close()


class TestHanapWorker(unittest.TestCase):
    def _make_fake(self) -> HanapWorker:
        return HanapWorker(command=[sys.executable, FAKE_WORKER])

    def test_drops_stale_out_of_order_search_response(self) -> None:
        worker = self._make_fake()
        worker.start()
        try:
            id1 = worker.search("slow_first")
            id2 = worker.search("fast_second")
            self.assertGreater(id2, id1)

            msg = wait_event(worker.events)
            self.assertEqual(msg["id"], id2)
            self.assertEqual(msg["data"]["hits"][0]["filename"], "new.txt")

            # Follow-up stats response should arrive with no stale id1 response in between.
            id3 = worker.stats()
            next_msg = wait_event(worker.events)
            self.assertEqual(next_msg["id"], id3)
            self.assertEqual(next_msg["data"]["doc_count"], 7)
        finally:
            worker.shutdown()

    def test_emits_worker_exited_on_crash_and_recovers_on_restart(self) -> None:
        worker = self._make_fake()
        worker.start()
        try:
            worker.open_folder("__CRASH__")
            msg = wait_event(worker.events)
            self.assertEqual(msg["type"], "event")
            self.assertEqual(msg["event"], "worker_exited")
            self.assertEqual(msg["data"]["returncode"], 42)
            self.assertIn("boom simulated crash", msg["data"]["stderr"])

            worker.restart()
            id_after = worker.stats()
            reply = wait_event(worker.events)
            self.assertEqual(reply["id"], id_after)
            self.assertEqual(reply["ok"], True)
        finally:
            worker.shutdown()

    def test_integration_with_real_core_binary_when_present(self) -> None:
        binary = find_core_binary()
        if not binary.exists():
            self.skipTest(f"core binary not built at {binary}")
        with tempfile.TemporaryDirectory() as docs_dir, tempfile.TemporaryDirectory() as idx_dir:
            (Path(docs_dir) / "sample.txt").write_text(
                "Offline search with Hanap works fast.", encoding="utf-8"
            )
            worker = HanapWorker(
                command=[str(binary), "serve"],
                env={**os.environ, "HANAP_INDEX_BASE": idx_dir},
            )
            worker.start()
            try:
                open_id = worker.open_folder(docs_dir)
                seen_done = False
                seen_open = False
                for _ in range(10):
                    msg = wait_event(worker.events, timeout=5.0)
                    if msg.get("type") == "response" and msg.get("id") == open_id:
                        self.assertTrue(msg["ok"])
                        seen_open = True
                    if msg.get("type") == "event" and msg.get("event") == "index_done":
                        self.assertEqual(msg["data"]["indexed"], 1)
                        seen_done = True
                    if seen_open and seen_done:
                        break
                self.assertTrue(seen_open and seen_done)

                sid = worker.search("Hanap", exts=["txt"])
                res = wait_event(worker.events, timeout=5.0)
                self.assertEqual(res["id"], sid)
                self.assertEqual(res["data"]["total"], 1)
            finally:
                worker.shutdown()


if __name__ == "__main__":
    unittest.main()
