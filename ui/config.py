"""Persistent local configuration (Recent Folders + window geometry) using stdlib only."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any

MAX_RECENT_FOLDERS = 10
MAX_SAVED_SEARCHES = 12
VALID_THEMES = ("system", "light", "dark")


def default_config_path() -> Path:
    if sys.platform == "win32":
        base = os.environ.get("LOCALAPPDATA") or os.environ.get("APPDATA") or str(Path.home())
        return Path(base) / "hanap" / "config.json"
    xdg = os.environ.get("XDG_CONFIG_HOME")
    if xdg:
        return Path(xdg) / "hanap" / "config.json"
    return Path.home() / ".config" / "hanap" / "config.json"


def _default_config() -> dict[str, Any]:
    return {"recent_folders": [], "saved_searches": [], "geometry": "1200x780", "theme": "system"}


def _clean_saved_searches(raw: Any) -> list[dict[str, str]]:
    if not isinstance(raw, list):
        return []
    out: list[dict[str, str]] = []
    seen: set[tuple[str, str]] = set()
    for item in raw:
        if not isinstance(item, dict):
            continue
        query = str(item.get("query", "")).strip()
        flt = str(item.get("filter", "All")).strip() or "All"
        if not query:
            continue
        key = (query.lower(), flt)
        if key in seen:
            continue
        seen.add(key)
        out.append({"query": query, "filter": flt})
        if len(out) >= MAX_SAVED_SEARCHES:
            break
    return out


def load_config(path: Path | None = None) -> dict[str, Any]:
    cfg_path = path or default_config_path()
    if not cfg_path.exists():
        return _default_config()
    try:
        data = json.loads(cfg_path.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return _default_config()
        recent = data.get("recent_folders")
        if not isinstance(recent, list):
            recent = []
        recent = [str(item) for item in recent if isinstance(item, str) and item.strip()]
        geometry = data.get("geometry")
        if not isinstance(geometry, str) or not geometry.strip():
            geometry = "1200x780"
        theme = data.get("theme")
        if theme not in VALID_THEMES:
            theme = "system"
        return {
            "recent_folders": recent[:MAX_RECENT_FOLDERS],
            "saved_searches": _clean_saved_searches(data.get("saved_searches")),
            "geometry": geometry,
            "theme": theme,
        }
    except (OSError, json.JSONDecodeError):
        return _default_config()


def save_config(config: dict[str, Any], path: Path | None = None) -> None:
    cfg_path = path or default_config_path()
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = cfg_path.with_suffix(".json.tmp")
    payload = json.dumps(config, indent=2, ensure_ascii=False)
    tmp_path.write_text(payload, encoding="utf-8")
    os.replace(tmp_path, cfg_path)


def _norm_key(folder: str) -> str:
    cleaned = folder.rstrip("\\/") or folder
    return cleaned.lower() if sys.platform == "win32" else cleaned


def add_recent_folder(config: dict[str, Any], folder: str) -> dict[str, Any]:
    target = folder.strip()
    if not target:
        return config
    target_key = _norm_key(target)
    existing = config.get("recent_folders", [])
    deduped = [item for item in existing if _norm_key(item) != target_key]
    config["recent_folders"] = [target, *deduped][:MAX_RECENT_FOLDERS]
    return config


def add_saved_search(config: dict[str, Any], query: str, ext_filter: str = "All") -> dict[str, Any]:
    q = query.strip()
    f = (ext_filter or "All").strip() or "All"
    if not q:
        return config
    key = (q.lower(), f)
    existing = _clean_saved_searches(config.get("saved_searches"))
    deduped = [item for item in existing if (item["query"].lower(), item["filter"]) != key]
    config["saved_searches"] = [{"query": q, "filter": f}, *deduped][:MAX_SAVED_SEARCHES]
    return config


def remove_saved_search(config: dict[str, Any], query: str, ext_filter: str = "All") -> dict[str, Any]:
    key = (query.strip().lower(), (ext_filter or "All").strip() or "All")
    existing = _clean_saved_searches(config.get("saved_searches"))
    config["saved_searches"] = [
        item for item in existing if (item["query"].lower(), item["filter"]) != key
    ]
    return config
