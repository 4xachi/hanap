"""Persistent local configuration (Recent Folders + window geometry) using stdlib only."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any

MAX_RECENT_FOLDERS = 10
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
    return {"recent_folders": [], "geometry": "960x640", "theme": "system"}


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
            geometry = "960x640"
        theme = data.get("theme")
        if theme not in VALID_THEMES:
            theme = "system"
        return {
            "recent_folders": recent[:MAX_RECENT_FOLDERS],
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
