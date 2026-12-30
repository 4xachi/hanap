"""Tiny NDJSON fake worker for unit testing `ui.worker.HanapWorker`."""

from __future__ import annotations

import json
import sys
import time


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main() -> None:
    pending_search: dict | None = None
    for line in sys.stdin:
        raw = line.strip()
        if not raw:
            continue
        req = json.loads(raw)
        op = req.get("op")
        req_id = req.get("id", 0)

        if op == "search":
            q = req.get("query", "")
            if q == "slow_first":
                pending_search = {"id": req_id, "query": q}
                continue
            if q == "fast_second":
                emit(
                    {
                        "type": "response",
                        "id": req_id,
                        "ok": True,
                        "elapsed_ms": 0.5,
                        "data": {"total": 1, "hits": [{"filename": "new.txt"}]},
                    }
                )
                if pending_search is not None:
                    emit(
                        {
                            "type": "response",
                            "id": pending_search["id"],
                            "ok": True,
                            "elapsed_ms": 50.0,
                            "data": {"total": 1, "hits": [{"filename": "stale.txt"}]},
                        }
                    )
                    pending_search = None
                continue
            emit(
                {
                    "type": "response",
                    "id": req_id,
                    "ok": True,
                    "elapsed_ms": 0.2,
                    "data": {"total": 0, "hits": []},
                }
            )
        elif op == "stats":
            sys.stderr.write("diagnostic log line\n" * 5)
            sys.stderr.flush()
            emit(
                {
                    "type": "response",
                    "id": req_id,
                    "ok": True,
                    "elapsed_ms": 0.1,
                    "data": {"doc_count": 7},
                }
            )
        elif op == "open_folder" and req.get("path") == "__CRASH__":
            sys.stderr.write("boom simulated crash\n")
            sys.stderr.flush()
            time.sleep(0.05)
            sys.exit(42)
        elif op == "shutdown":
            emit({"type": "response", "id": req_id, "ok": True, "elapsed_ms": 0.1, "data": {"accepted": True}})
            return
        else:
            emit({"type": "response", "id": req_id, "ok": True, "elapsed_ms": 0.1, "data": {"accepted": True}})


if __name__ == "__main__":
    main()
