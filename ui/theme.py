"""Apple HIG-inspired semantic Light/Dark tokens and platform helpers (stdlib only)."""

from __future__ import annotations

import ctypes
import sys
import tkinter as tk
from tkinter import font as tkfont
from typing import Any

LIGHT: dict[str, Any] = {
    "bg": "#F5F5F7",
    "surface": "#FFFFFF",
    "surface_alt": "#EFEFF4",
    "track": "#E9E9EE",
    "border": "#E5E5EA",
    "border_strong": "#D1D1D6",
    "border_focus": "#007AFF",
    "text": "#1D1D1F",
    "text_secondary": "#6E6E73",
    "text_tertiary": "#8E8E93",
    "accent": "#007AFF",
    "accent_hover": "#0066D6",
    "accent_press": "#0055B3",
    "accent_fg": "#FFFFFF",
    "accent_soft": "#E8F2FF",
    "btn_bg": "#FFFFFF",
    "btn_hover": "#F0F0F5",
    "btn_press": "#E5E5EA",
    "row_hover": "#F5F5F9",
    "row_selected": "#EBF3FF",
    "row_accent": "#007AFF",
    "hit_bg": "#FFE58F",
    "hit_fg": "#1D1D1F",
    "banner_bg": "#FFF1F0",
    "banner_fg": "#A8071A",
    "banner_border": "#FFCCC7",
    "sep": "#EBEBF0",
    "scroll_bg": "#F5F5F7",
    "scroll_thumb": "#C7C7CC",
    "scroll_active": "#AEAEB2",
    "ext_pills": {
        "pdf": ("#FEE2E2", "#B91C1C"),
        "docx": ("#DBEAFE", "#1D4ED8"),
        "xlsx": ("#DCFCE7", "#15803D"),
        "pptx": ("#FFEDD5", "#C2410C"),
        "default": ("#F2F2F7", "#48484A"),
    },
}

DARK: dict[str, Any] = {
    "bg": "#1C1C1E",
    "surface": "#2C2C2E",
    "surface_alt": "#3A3A3C",
    "track": "#252528",
    "border": "#38383A",
    "border_strong": "#48484A",
    "border_focus": "#0A84FF",
    "text": "#F5F5F7",
    "text_secondary": "#AEAEB2",
    "text_tertiary": "#8E8E93",
    "accent": "#0A84FF",
    "accent_hover": "#2A96FF",
    "accent_press": "#006FD6",
    "accent_fg": "#FFFFFF",
    "accent_soft": "#17304D",
    "btn_bg": "#3A3A3C",
    "btn_hover": "#48484A",
    "btn_press": "#545458",
    "row_hover": "#333336",
    "row_selected": "#1D3552",
    "row_accent": "#0A84FF",
    "hit_bg": "#5C4813",
    "hit_fg": "#FFD60A",
    "banner_bg": "#3A1D1F",
    "banner_fg": "#FF9A9E",
    "banner_border": "#6B292D",
    "sep": "#38383A",
    "scroll_bg": "#2C2C2E",
    "scroll_thumb": "#545458",
    "scroll_active": "#6C6C70",
    "ext_pills": {
        "pdf": ("#451A1C", "#FCA5A5"),
        "docx": ("#172B4D", "#93C5FD"),
        "xlsx": ("#143322", "#86EFAC"),
        "pptx": ("#432512", "#FDBA74"),
        "default": ("#3A3A3C", "#D1D1D6"),
    },
}

VALID_THEMES = ("system", "light", "dark")


def detect_system_theme() -> str:
    """Detect OS light/dark preference; defaults to light on non-Windows or error."""
    if sys.platform != "win32":
        return "light"
    try:
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        ) as key:
            value, _ = winreg.QueryValueEx(key, "AppsUseLightTheme")
            return "dark" if int(value) == 0 else "light"
    except OSError:
        return "light"


def resolve_theme(pref: str) -> tuple[str, dict[str, Any]]:
    """Resolve a stored theme preference ('system' | 'light' | 'dark') to (mode, palette)."""
    mode = pref if pref in ("light", "dark") else detect_system_theme()
    return mode, (DARK if mode == "dark" else LIGHT)


def apply_windows_titlebar_theme(root: tk.Tk, dark: bool) -> None:
    """Enable native Windows 10/11 immersive dark/light titlebar when available."""
    if sys.platform != "win32":
        return
    try:
        root.update_idletasks()
        hwnd = ctypes.windll.user32.GetParent(root.winfo_id()) or root.winfo_id()
        value = ctypes.c_int(1 if dark else 0)
        for attr in (20, 19):  # DWMWA_USE_IMMERSIVE_DARK_MODE (Win11/Win10 20H1+, older Win10)
            res = ctypes.windll.dwmapi.DwmSetWindowAttribute(
                hwnd, attr, ctypes.byref(value), ctypes.sizeof(value)
            )
            if res == 0:
                break
    except Exception:
        pass


def pick_ui_font(root: tk.Tk) -> str:
    """Pick the cleanest platform UI font with graceful fallbacks."""
    try:
        available = set(tkfont.families(root))
    except tk.TclError:
        available = set()
    for candidate in ("Segoe UI Variable Text", "Segoe UI Variable", "Segoe UI", "SF Pro Text"):
        if candidate in available:
            return candidate
    return "Helvetica"


def ext_pill_colors(palette: dict[str, Any], ext: str) -> tuple[str, str]:
    pills = palette["ext_pills"]
    return pills.get(ext.lower(), pills["default"])


def format_file_size(size_bytes: int) -> str:
    """Format byte counts concisely for search metadata rows."""
    if size_bytes < 0:
        return ""
    if size_bytes < 1024:
        return f"{size_bytes} B"
    if size_bytes < 1024 * 1024:
        kb = size_bytes / 1024
        return f"{kb:.0f} KB" if kb >= 100 else f"{kb:.1f} KB"
    mb = size_bytes / (1024 * 1024)
    return f"{mb:.0f} MB" if mb >= 100 else f"{mb:.1f} MB"
