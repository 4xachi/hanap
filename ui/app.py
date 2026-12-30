"""Native Apple HIG-inspired desktop window for Hanap using Python stdlib tkinter only."""

from __future__ import annotations

import ctypes
import datetime as dt
import os
import queue
import subprocess
import sys
import tkinter as tk
from pathlib import Path
from tkinter import filedialog, messagebox, ttk
from typing import Any

from ui.config import add_recent_folder, load_config, save_config
from ui.theme import (
    apply_windows_titlebar_theme,
    ext_pill_colors,
    format_file_size,
    pick_ui_font,
    resolve_theme,
)
from ui.worker import HanapWorker, find_core_binary

DEBOUNCE_MS = 20
POLL_INTERVAL_MS = 16

FILTER_CHIPS: list[tuple[str, list[str]]] = [
    ("All", []),
    ("PDF", ["pdf"]),
    ("DOCX", ["docx"]),
    ("XLSX", ["xlsx"]),
    ("PPTX", ["pptx"]),
    ("Text", ["txt", "md", "csv", "json", "log"]),
]

EXT_TAG_KEYS = ("pdf", "docx", "xlsx", "pptx", "default")


def _enable_windows_dpi_awareness() -> None:
    if sys.platform != "win32":
        return
    try:
        ctypes.windll.shcore.SetProcessDpiAwareness(1)
    except Exception:
        pass


def _format_mtime(mtime_ns: int) -> str:
    if mtime_ns <= 0:
        return ""
    try:
        return dt.datetime.fromtimestamp(mtime_ns / 1_000_000_000).strftime("%b %d, %Y")
    except (OSError, OverflowError, ValueError):
        return ""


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


def _pill_tag_for_ext(ext: str) -> str:
    low = ext.lower()
    return f"ext_{low}" if low in ("pdf", "docx", "xlsx", "pptx") else "ext_default"


class HanapApp:
    """Fast, keyboard-first desktop search UI with Apple HIG tokens and zero UI lag."""

    def __init__(self, root: tk.Tk) -> None:
        self.root = root
        self.root.title("Hanap")
        self.config_data = load_config()
        self.root.geometry(self.config_data.get("geometry", "960x640"))
        self.root.minsize(680, 440)

        self._font = pick_ui_font(self.root)
        self._theme_mode, self._p = resolve_theme(self.config_data.get("theme", "system"))

        self.worker = HanapWorker()
        self._current_folder: str | None = None
        self._syncing = False
        self._active_filter = "All"
        self._debounce_job: str | None = None
        self._poll_job: str | None = None
        self._closing = False
        self._search_focused = False
        self._hits: list[dict[str, Any]] = []
        self._hit_ranges: list[tuple[str, str]] = []
        self._selected_idx = -1
        self._hovered_idx = -1
        self._empty_mode: str = "onboarding"
        self._empty_message: str = "Choose a folder to search every document inside it."
        self._latest_search_req_id = 0
        self._open_req_id = 0
        self._last_sync_summary: dict[str, Any] | None = None

        self._style = ttk.Style(self.root)
        try:
            self._style.theme_use("clam")
        except tk.TclError:
            pass

        self._build_ui()
        self._apply_theme()
        self._bind_events()
        self._render_empty(
            "onboarding",
            "Choose a folder to search every document inside it.",
        )
        self._start_worker()

        self.root.protocol("WM_DELETE_WINDOW", self._on_close)
        self._poll_job = self.root.after(POLL_INTERVAL_MS, self._drain_events)

        recent = self.config_data.get("recent_folders", [])
        if recent and Path(recent[0]).is_dir():
            self._open_folder(recent[0])

    # ── UI Construction ──────────────────────────────────────────────────────

    def _build_ui(self) -> None:
        self.outer = tk.Frame(self.root, padx=20, pady=16)
        self.outer.pack(fill=tk.BOTH, expand=True)

        # 1. Slim top toolbar
        self.top_bar = tk.Frame(self.outer)
        self.top_bar.pack(fill=tk.X, pady=(0, 14))

        self.open_btn = tk.Button(
            self.top_bar,
            text="Open Folder",
            font=(self._font, 9, "bold"),
            relief=tk.FLAT,
            bd=0,
            highlightthickness=0,
            padx=12,
            pady=6,
            cursor="hand2",
            command=self._choose_folder,
        )
        self.open_btn.pack(side=tk.LEFT)
        self._wire_button_feedback(self.open_btn, kind="primary")

        self.recent_var = tk.StringVar(value="")
        self.recent_wrap = tk.Frame(self.top_bar, padx=1, pady=1)
        self.recent_wrap.pack(side=tk.LEFT, fill=tk.X, expand=True, padx=10)
        self.recent_combo = ttk.Combobox(
            self.recent_wrap,
            textvariable=self.recent_var,
            values=self.config_data.get("recent_folders", []),
            state="readonly",
            font=(self._font, 9),
            style="Hanap.TCombobox",
        )
        self.recent_combo.pack(fill=tk.X, expand=True)
        self.recent_combo.bind("<<ComboboxSelected>>", self._on_recent_selected)

        self.reindex_wrap = tk.Frame(self.top_bar, padx=1, pady=1)
        self.reindex_wrap.pack(side=tk.LEFT, padx=(0, 8))
        self.reindex_btn = tk.Button(
            self.reindex_wrap,
            text="Re-index",
            font=(self._font, 9),
            relief=tk.FLAT,
            bd=0,
            highlightthickness=0,
            padx=12,
            pady=5,
            cursor="hand2",
            command=self._on_reindex_or_cancel,
        )
        self.reindex_btn.pack()
        self._wire_button_feedback(self.reindex_btn, kind="secondary")

        self.theme_wrap = tk.Frame(self.top_bar, padx=1, pady=1)
        self.theme_wrap.pack(side=tk.RIGHT)
        self.theme_btn = tk.Button(
            self.theme_wrap,
            text="☾",
            font=(self._font, 10),
            relief=tk.FLAT,
            bd=0,
            highlightthickness=0,
            width=3,
            pady=4,
            cursor="hand2",
            command=self._toggle_theme,
        )
        self.theme_btn.pack()
        self._wire_button_feedback(self.theme_btn, kind="secondary")

        # 2. Spotlight hero search card (outer frame acts as crisp 1px/2px focus ring)
        self.search_ring = tk.Frame(self.outer, padx=1, pady=1)
        self.search_ring.pack(fill=tk.X, pady=(0, 12))

        self.search_card = tk.Frame(self.search_ring, padx=14, pady=10)
        self.search_card.pack(fill=tk.X)

        self.search_icon = tk.Label(self.search_card, text="⌕", font=(self._font, 15))
        self.search_icon.pack(side=tk.LEFT, padx=(0, 8))

        self.query_var = tk.StringVar()
        self.search_entry = tk.Entry(
            self.search_card,
            textvariable=self.query_var,
            font=(self._font, 15),
            relief=tk.FLAT,
            bd=0,
            highlightthickness=0,
        )
        self.search_entry.pack(side=tk.LEFT, fill=tk.X, expand=True)

        self.clear_btn = tk.Button(
            self.search_card,
            text="✕",
            font=(self._font, 10),
            relief=tk.FLAT,
            bd=0,
            highlightthickness=0,
            padx=6,
            pady=2,
            cursor="hand2",
            command=self._clear_search,
        )
        self._wire_button_feedback(self.clear_btn, kind="ghost")

        self.latency_var = tk.StringVar(value="")
        self.latency_label = tk.Label(
            self.search_card,
            textvariable=self.latency_var,
            font=(self._font, 9),
            anchor="e",
            padx=6,
            pady=2,
        )
        self.latency_label.pack(side=tk.RIGHT, padx=(8, 0))

        # 3. Apple-style segmented filter control
        self.chip_outer = tk.Frame(self.outer)
        self.chip_outer.pack(fill=tk.X, pady=(0, 12))

        self.seg_track = tk.Frame(self.chip_outer, padx=3, pady=3)
        self.seg_track.pack(side=tk.LEFT)

        self._chip_buttons: dict[str, tk.Button] = {}
        for label, _exts in FILTER_CHIPS:
            btn = tk.Button(
                self.seg_track,
                text=label,
                font=(self._font, 9),
                relief=tk.FLAT,
                bd=0,
                highlightthickness=0,
                padx=13,
                pady=4,
                cursor="hand2",
                command=lambda name=label: self._set_filter(name),
            )
            btn.pack(side=tk.LEFT, padx=1)
            btn.bind("<Enter>", lambda _e, name=label: self._on_chip_hover(name, True))
            btn.bind("<Leave>", lambda _e, name=label: self._on_chip_hover(name, False))
            btn.bind("<ButtonPress-1>", lambda _e, name=label: self._on_chip_press(name))
            self._chip_buttons[label] = btn

        # Worker crash banner (hidden unless worker exits unexpectedly)
        self.banner_border = tk.Frame(self.outer, padx=1, pady=1)
        self.banner_frame = tk.Frame(self.banner_border, padx=12, pady=8)
        self.banner_frame.pack(fill=tk.X)
        self.banner_label = tk.Label(
            self.banner_frame, text="", font=(self._font, 9), anchor="w"
        )
        self.banner_label.pack(side=tk.LEFT, fill=tk.X, expand=True)
        self.banner_btn = tk.Button(
            self.banner_frame,
            text="Restart Worker",
            font=(self._font, 9, "bold"),
            relief=tk.FLAT,
            bd=0,
            highlightthickness=0,
            padx=10,
            pady=4,
            cursor="hand2",
            command=self._restart_worker,
        )
        self.banner_btn.pack(side=tk.RIGHT)
        self._wire_button_feedback(self.banner_btn, kind="primary")

        # 4. Elevated results card (single fast scrollable tk.Text widget)
        self.results_border = tk.Frame(self.outer, padx=1, pady=1)
        self.results_border.pack(fill=tk.BOTH, expand=True)

        self.results_inner = tk.Frame(self.results_border)
        self.results_inner.pack(fill=tk.BOTH, expand=True)

        self.results_text = tk.Text(
            self.results_inner,
            wrap=tk.WORD,
            cursor="arrow",
            borderwidth=0,
            relief=tk.FLAT,
            highlightthickness=0,
            padx=16,
            pady=12,
            spacing1=1,
            spacing3=1,
            state=tk.DISABLED,
            font=(self._font, 10),
        )
        self.scrollbar = ttk.Scrollbar(
            self.results_inner,
            orient=tk.VERTICAL,
            command=self.results_text.yview,
            style="Hanap.Vertical.TScrollbar",
        )
        self.results_text.configure(yscrollcommand=self.scrollbar.set)
        self.results_text.pack(side=tk.LEFT, fill=tk.BOTH, expand=True)
        self.scrollbar.pack(side=tk.RIGHT, fill=tk.Y)

        # Context menu
        self.context_menu = tk.Menu(self.root, tearoff=0, font=(self._font, 9))
        self.context_menu.add_command(label="Open File", command=self._open_selected)
        self.context_menu.add_command(label="Reveal in Explorer", command=self._reveal_selected)
        self.context_menu.add_separator()
        self.context_menu.add_command(label="Copy Full Path", command=self._copy_selected_path)

        # 5. Minimal status bar (progress bar shown only during Sync)
        self.status_row = tk.Frame(self.outer)
        self.status_row.pack(fill=tk.X, pady=(10, 0))

        self.status_var = tk.StringVar(value="Choose a folder to begin indexing.")
        self.status_label = tk.Label(
            self.status_row,
            textvariable=self.status_var,
            font=(self._font, 9),
            anchor="w",
        )
        self.status_label.pack(side=tk.LEFT, fill=tk.X, expand=True)

        self.progress = ttk.Progressbar(
            self.status_row,
            mode="determinate",
            length=160,
            style="Hanap.Horizontal.TProgressbar",
        )

        self.hint_label = tk.Label(
            self.status_row,
            text="Ctrl+F Search  ·  ↑↓ Navigate  ·  Enter Open  ·  Ctrl+Shift+D Theme",
            font=(self._font, 8),
            anchor="e",
        )
        self.hint_label.pack(side=tk.RIGHT, padx=(12, 0))

    # ── Theme & Visual Polish ────────────────────────────────────────────────

    def _wire_button_feedback(self, btn: tk.Button, *, kind: str) -> None:
        def _colors() -> tuple[str, str, str]:
            p = self._p
            if kind == "primary":
                return p["accent"], p["accent_hover"], p["accent_press"]
            if kind == "secondary":
                return p["btn_bg"], p["btn_hover"], p["btn_press"]
            return p["surface"], p["surface_alt"], p["track"]

        btn.bind("<Enter>", lambda _e: btn.configure(bg=_colors()[1], activebackground=_colors()[2]))
        btn.bind("<Leave>", lambda _e: btn.configure(bg=_colors()[0]))
        btn.bind("<ButtonPress-1>", lambda _e: btn.configure(bg=_colors()[2]))
        btn.bind("<ButtonRelease-1>", lambda _e: btn.configure(bg=_colors()[1]))

    def _on_chip_hover(self, name: str, entering: bool) -> None:
        btn = self._chip_buttons[name]
        if name == self._active_filter:
            return
        btn.configure(bg=self._p["surface_alt"] if entering else self._p["track"])

    def _on_chip_press(self, name: str) -> None:
        btn = self._chip_buttons[name]
        if name != self._active_filter:
            btn.configure(bg=self._p["border"])

    def _refresh_chip_styles(self) -> None:
        p = self._p
        for label, btn in self._chip_buttons.items():
            if label == self._active_filter:
                btn.configure(
                    bg=p["surface"],
                    fg=p["text"],
                    activebackground=p["surface"],
                    activeforeground=p["text"],
                    font=(self._font, 9, "bold"),
                )
            else:
                btn.configure(
                    bg=p["track"],
                    fg=p["text_secondary"],
                    activebackground=p["surface_alt"],
                    activeforeground=p["text"],
                    font=(self._font, 9),
                )

    def _update_search_ring(self) -> None:
        p = self._p
        if self._search_focused:
            self.search_ring.configure(bg=p["border_focus"], padx=2, pady=2)
            self.search_card.configure(padx=13, pady=9)
        else:
            self.search_ring.configure(bg=p["border"], padx=1, pady=1)
            self.search_card.configure(padx=14, pady=10)

    def _toggle_theme(self, _event: Any = None) -> str:
        next_mode = "light" if self._theme_mode == "dark" else "dark"
        self.config_data["theme"] = next_mode
        self._theme_mode, self._p = resolve_theme(next_mode)
        self._apply_theme()
        try:
            save_config(self.config_data)
        except OSError:
            pass
        return "break"

    def _apply_theme(self) -> None:
        p = self._p
        is_dark = self._theme_mode == "dark"
        apply_windows_titlebar_theme(self.root, is_dark)

        self.root.configure(bg=p["bg"])
        self.outer.configure(bg=p["bg"])
        self.top_bar.configure(bg=p["bg"])
        self.chip_outer.configure(bg=p["bg"])
        self.status_row.configure(bg=p["bg"])

        # Top toolbar controls
        self.open_btn.configure(
            bg=p["accent"],
            fg=p["accent_fg"],
            activebackground=p["accent_press"],
            activeforeground=p["accent_fg"],
        )
        self.recent_wrap.configure(bg=p["border"])
        self.reindex_wrap.configure(bg=p["border"])
        self.reindex_btn.configure(
            bg=p["btn_bg"],
            fg=p["text"],
            activebackground=p["btn_press"],
            activeforeground=p["text"],
        )
        self.theme_wrap.configure(bg=p["border"])
        self.theme_btn.configure(
            text="☀" if is_dark else "☾",
            bg=p["btn_bg"],
            fg=p["text_secondary"],
            activebackground=p["btn_press"],
            activeforeground=p["text"],
        )

        # Spotlight search card
        self._update_search_ring()
        self.search_card.configure(bg=p["surface"])
        self.search_icon.configure(
            bg=p["surface"],
            fg=p["accent"] if self._search_focused else p["text_tertiary"],
        )
        self.search_entry.configure(
            bg=p["surface"],
            fg=p["text"],
            insertbackground=p["accent"],
            selectbackground=p["accent_soft"],
            selectforeground=p["text"],
        )
        self.clear_btn.configure(
            bg=p["surface"],
            fg=p["text_tertiary"],
            activebackground=p["surface_alt"],
            activeforeground=p["text"],
        )
        self.latency_label.configure(
            bg=p["surface_alt"] if self.latency_var.get() else p["surface"],
            fg=p["text_secondary"],
        )

        # Segmented filter track
        self.seg_track.configure(bg=p["track"])
        self._refresh_chip_styles()

        # Crash banner
        self.banner_border.configure(bg=p["banner_border"])
        self.banner_frame.configure(bg=p["banner_bg"])
        self.banner_label.configure(bg=p["banner_bg"], fg=p["banner_fg"])
        self.banner_btn.configure(
            bg=p["accent"],
            fg=p["accent_fg"],
            activebackground=p["accent_press"],
            activeforeground=p["accent_fg"],
        )

        # Results card
        self.results_border.configure(bg=p["border"])
        self.results_inner.configure(bg=p["surface"])
        self.results_text.configure(
            bg=p["surface"],
            fg=p["text"],
            selectbackground=p["accent_soft"],
            selectforeground=p["text"],
        )

        # Text tags
        self.results_text.tag_configure("filename", font=(self._font, 11, "bold"), foreground=p["text"])
        self.results_text.tag_configure("meta", font=(self._font, 8), foreground=p["text_tertiary"])
        self.results_text.tag_configure("rel_path", font=(self._font, 9), foreground=p["text_secondary"])
        self.results_text.tag_configure("snippet", font=(self._font, 9), foreground=p["text_secondary"])
        self.results_text.tag_configure(
            "hit",
            font=(self._font, 9, "bold"),
            foreground=p["hit_fg"],
            background=p["hit_bg"],
        )
        self.results_text.tag_configure("sep", font=(self._font, 4), foreground=p["sep"])
        self.results_text.tag_configure("hover", background=p["row_hover"])
        self.results_text.tag_configure("selected", background=p["row_selected"])
        self.results_text.tag_configure("accent_bar", foreground=p["row_accent"], font=(self._font, 11, "bold"))
        self.results_text.tag_configure("empty_title", font=(self._font, 15, "bold"), foreground=p["text"], justify="center")
        self.results_text.tag_configure("empty_sub", font=(self._font, 10), foreground=p["text_secondary"], justify="center")
        self.results_text.tag_configure("empty_hint", font=(self._font, 9), foreground=p["text_tertiary"], justify="center")

        for key in EXT_TAG_KEYS:
            pill_bg, pill_fg = ext_pill_colors(p, key)
            self.results_text.tag_configure(
                f"ext_{key}",
                font=(self._font, 8, "bold"),
                background=pill_bg,
                foreground=pill_fg,
            )

        # Layering: selected above hover
        self.results_text.tag_lower("hover")
        self.results_text.tag_raise("selected", "hover")

        # Context menu & status bar
        self.context_menu.configure(
            bg=p["surface"],
            fg=p["text"],
            activebackground=p["accent"],
            activeforeground=p["accent_fg"],
            borderwidth=1,
        )
        self.status_label.configure(bg=p["bg"], fg=p["text_secondary"])
        self.hint_label.configure(bg=p["bg"], fg=p["text_tertiary"])

        # ttk styles (Combobox, thin Scrollbar, slim 4px Progressbar)
        self._style.configure(
            "Hanap.TCombobox",
            fieldbackground=p["surface"],
            background=p["surface_alt"],
            foreground=p["text"],
            arrowcolor=p["text_secondary"],
            borderwidth=0,
            padding=(8, 4),
        )
        self._style.map(
            "Hanap.TCombobox",
            fieldbackground=[("readonly", p["surface"])],
            foreground=[("readonly", p["text"])],
            background=[("active", p["btn_hover"])],
        )
        self.root.option_add("*TCombobox*Listbox.background", p["surface"])
        self.root.option_add("*TCombobox*Listbox.foreground", p["text"])
        self.root.option_add("*TCombobox*Listbox.selectBackground", p["accent"])
        self.root.option_add("*TCombobox*Listbox.selectForeground", p["accent_fg"])

        self._style.configure(
            "Hanap.Vertical.TScrollbar",
            troughcolor=p["surface"],
            background=p["scroll_thumb"],
            borderwidth=0,
            arrowsize=0,
            width=8,
        )
        self._style.map(
            "Hanap.Vertical.TScrollbar",
            background=[("active", p["scroll_active"])],
        )

        self._style.configure(
            "Hanap.Horizontal.TProgressbar",
            troughcolor=p["track"],
            background=p["accent"],
            borderwidth=0,
            thickness=5,
        )

    # ── Events & Bindings ────────────────────────────────────────────────────

    def _bind_events(self) -> None:
        self.query_var.trace_add("write", lambda *_: self._on_query_change())
        self.root.bind_all("<Control-f>", self._focus_search)
        self.root.bind_all("<Control-F>", self._focus_search)
        self.root.bind_all("<Control-Shift-D>", self._toggle_theme)
        self.root.bind_all("<Control-Shift-d>", self._toggle_theme)

        self.search_entry.bind("<FocusIn>", self._on_search_focus_in)
        self.search_entry.bind("<FocusOut>", self._on_search_focus_out)
        self.search_entry.bind("<Escape>", self._clear_search)
        self.search_entry.bind("<Down>", lambda _e: self._move_selection(1))
        self.search_entry.bind("<Up>", lambda _e: self._move_selection(-1))
        self.search_entry.bind("<Return>", lambda _e: self._open_selected())

        self.results_text.bind("<Button-1>", self._on_result_click)
        self.results_text.bind("<Double-Button-1>", self._on_result_double_click)
        self.results_text.bind("<Button-3>", self._on_result_right_click)
        self.results_text.bind("<Motion>", self._on_result_motion)
        self.results_text.bind("<Leave>", self._on_result_leave)
        self.results_text.bind("<Down>", lambda _e: self._move_selection(1))
        self.results_text.bind("<Up>", lambda _e: self._move_selection(-1))
        self.results_text.bind("<Return>", lambda _e: self._open_selected())
        self.search_entry.focus_set()

    def _on_search_focus_in(self, _event: Any = None) -> None:
        self._search_focused = True
        self._update_search_ring()
        self.search_icon.configure(fg=self._p["accent"])

    def _on_search_focus_out(self, _event: Any = None) -> None:
        self._search_focused = False
        self._update_search_ring()
        self.search_icon.configure(fg=self._p["text_tertiary"])

    def _on_query_change(self) -> None:
        has_text = bool(self.query_var.get())
        if has_text and not self.clear_btn.winfo_ismapped():
            self.clear_btn.pack(side=tk.RIGHT, padx=(4, 0), before=self.latency_label)
        elif not has_text and self.clear_btn.winfo_ismapped():
            self.clear_btn.pack_forget()
        self._schedule_search()

    # ── Worker Lifecycle ─────────────────────────────────────────────────────

    def _start_worker(self) -> None:
        binary = find_core_binary()
        if not binary.exists():
            self._show_banner(
                f"hanap-core binary not found at {binary}. Run: cargo build --release --manifest-path core/Cargo.toml"
            )
            return
        try:
            self.worker.start()
            self._hide_banner()
        except OSError as exc:
            self._show_banner(f"Failed to start Hanap worker: {exc}")

    def _restart_worker(self) -> None:
        try:
            self.worker.restart()
            self._hide_banner()
            if self._current_folder:
                self._open_folder(self._current_folder)
        except OSError as exc:
            self._show_banner(f"Restart failed: {exc}")

    def _show_banner(self, message: str) -> None:
        self.banner_label.config(text=message)
        self.banner_border.pack(fill=tk.X, pady=(0, 10), before=self.results_border)

    def _hide_banner(self) -> None:
        self.banner_border.pack_forget()

    def _choose_folder(self) -> None:
        chosen = filedialog.askdirectory(title="Select folder to index with Hanap")
        if chosen:
            self._open_folder(os.path.normpath(chosen))

    def _on_recent_selected(self, _event: Any) -> None:
        chosen = self.recent_var.get().strip()
        if chosen:
            self._open_folder(chosen)

    def _open_folder(self, folder: str) -> None:
        if not self.worker.is_running:
            self._show_banner("Hanap worker is not running. Click Restart Worker.")
            return
        self._current_folder = folder
        self.recent_var.set(folder)
        add_recent_folder(self.config_data, folder)
        self.recent_combo.configure(values=self.config_data["recent_folders"])
        save_config(self.config_data)
        self.status_var.set(f"Opening {folder}…")
        if not self.query_var.get().strip():
            self._render_empty("ready", "Type to search across your indexed folder.")
        try:
            self._open_req_id = self.worker.open_folder(folder)
        except (OSError, RuntimeError) as exc:
            self._show_banner(f"Worker error: {exc}")

    def _on_reindex_or_cancel(self) -> None:
        if not self.worker.is_running or not self._current_folder:
            return
        if self._syncing:
            self.worker.cancel_index()
            self.status_var.set("Cancelling sync…")
        else:
            self.worker.reindex()
            self._set_syncing(True)
            self.status_var.set("Starting incremental sync…")

    def _set_syncing(self, active: bool) -> None:
        self._syncing = active
        self.reindex_btn.configure(text="Cancel" if active else "Re-index")
        if active:
            if not self.progress.winfo_ismapped():
                self.progress.pack(side=tk.RIGHT, padx=(12, 0), before=self.hint_label)
        else:
            self.progress.configure(value=0, maximum=100)
            if self.progress.winfo_ismapped():
                self.progress.pack_forget()

    def _set_filter(self, name: str) -> None:
        self._active_filter = name
        self._refresh_chip_styles()
        self._run_search_now()

    def _active_exts(self) -> list[str]:
        for label, exts in FILTER_CHIPS:
            if label == self._active_filter:
                return exts
        return []

    def _focus_search(self, _event: Any = None) -> str:
        self.search_entry.focus_set()
        self.search_entry.selection_range(0, tk.END)
        return "break"

    def _clear_search(self, _event: Any = None) -> str:
        if self.query_var.get():
            self.query_var.set("")
        return "break"

    def _schedule_search(self) -> None:
        if self._debounce_job is not None:
            self.root.after_cancel(self._debounce_job)
        self._debounce_job = self.root.after(DEBOUNCE_MS, self._run_search_now)

    def _set_latency_badge(self, text: str) -> None:
        self.latency_var.set(text)
        self.latency_label.configure(
            bg=self._p["surface_alt"] if text else self._p["surface"]
        )

    def _run_search_now(self) -> None:
        self._debounce_job = None
        query = self.query_var.get().strip()
        if not query:
            self._latest_search_req_id = 0
            self._set_latency_badge("")
            if self._current_folder:
                self._render_empty("ready", "Type to search across your indexed folder.")
            else:
                self._render_empty("onboarding", "Choose a folder to search every document inside it.")
            return
        if not self.worker.is_running or not self._current_folder:
            return
        try:
            self._latest_search_req_id = self.worker.search(query, exts=self._active_exts(), limit=50)
        except (OSError, RuntimeError) as exc:
            self._show_banner(f"Search failed: {exc}")

    # ── Queue Polling & Message Handling ─────────────────────────────────────

    def _drain_events(self) -> None:
        if self._closing:
            return
        try:
            while True:
                msg = self.worker.events.get_nowait()
                self._handle_message(msg)
        except queue.Empty:
            pass
        if not self._closing:
            self._poll_job = self.root.after(POLL_INTERVAL_MS, self._drain_events)

    def _handle_message(self, msg: dict[str, Any]) -> None:
        mtype = msg.get("type")
        if mtype == "event":
            event = msg.get("event")
            data = msg.get("data") or {}
            if event == "index_progress":
                self._set_syncing(True)
                total = max(1, int(data.get("total_discovered", 1)))
                scanned = int(data.get("scanned", 0))
                self.progress.configure(maximum=total, value=min(scanned, total))
                self.status_var.set(
                    f"Syncing {scanned:,}/{total:,} · {data.get('indexed', 0):,} new · "
                    f"{data.get('updated', 0):,} updated · {data.get('no_text', 0):,} no text · "
                    f"{data.get('skipped', 0):,} skipped"
                )
            elif event == "index_done":
                self._set_syncing(False)
                self._last_sync_summary = data
                if data.get("cancelled"):
                    self.status_var.set(f"Cancelled · {data.get('doc_count', 0):,} indexed")
                else:
                    self.status_var.set(
                        f"Ready · {data.get('doc_count', 0):,} indexed · "
                        f"{data.get('no_text', 0):,} no text · "
                        f"{data.get('skipped', 0):,} skipped "
                        f"({data.get('elapsed_ms', 0.0):.0f} ms)"
                    )
                if self.query_var.get().strip():
                    self._run_search_now()
            elif event == "worker_exited":
                self._set_syncing(False)
                rc = data.get("returncode")
                stderr = (data.get("stderr") or "").strip().splitlines()
                tail = f" ({stderr[-1]})" if stderr else ""
                self._show_banner(f"Hanap worker exited unexpectedly (code {rc}){tail}.")
            return

        if mtype == "response":
            req_id = msg.get("id")
            if not msg.get("ok"):
                err = msg.get("error") or {}
                code = err.get("code", "error")
                message = err.get("message", "Unknown error")
                if req_id == self._open_req_id:
                    self._set_syncing(False)
                    self.status_var.set(message)
                    messagebox.showerror("Cannot Open Folder", f"{message} ({code})")
                return

            if req_id == self._open_req_id:
                data = msg.get("data") or {}
                self._set_syncing(True)
                self.status_var.set(
                    f"Opened ({data.get('doc_count', 0):,} cached) · syncing changes…"
                )
                if self.query_var.get().strip():
                    self._run_search_now()
            elif req_id == self._latest_search_req_id:
                data = msg.get("data") or {}
                hits = data.get("hits") or []
                total = int(data.get("total", len(hits)))
                elapsed = float(msg.get("elapsed_ms", 0.0))
                unit = "hit" if total == 1 else "hits"
                self._set_latency_badge(f"{elapsed:.1f} ms · {total:,} {unit}")
                if hits:
                    self._render_hits(hits)
                else:
                    self._render_empty("none", "No matching documents found.")

    # ── Results Rendering & Selection ────────────────────────────────────────

    def _render_empty(self, mode: str, subtitle: str) -> None:
        self._hits = []
        self._hit_ranges = []
        self._selected_idx = -1
        self._hovered_idx = -1
        self._empty_mode = mode
        self._empty_message = subtitle

        titles = {
            "onboarding": "Ctrl+F for your entire folder",
            "ready": "Ready to search",
            "none": "No matches",
        }
        hints = {
            "onboarding": "PDF  ·  DOCX  ·  XLSX  ·  PPTX  ·  TXT  ·  MD  ·  CSV  ·  JSON  ·  LOG",
            "ready": 'Try exact phrase "force majeure"  or  exclude a term with  -draft',
            "none": "Try fewer words, remove a filter chip, or click Re-index.",
        }

        txt = self.results_text
        txt.configure(state=tk.NORMAL)
        txt.delete("1.0", tk.END)
        txt.insert(tk.END, "\n\n\n\n")
        txt.insert(tk.END, f"{titles.get(mode, 'Hanap')}\n", "empty_title")
        txt.insert(tk.END, f"\n{subtitle}\n", "empty_sub")
        txt.insert(tk.END, f"\n{hints.get(mode, '')}\n", "empty_hint")
        txt.configure(state=tk.DISABLED)

    def _render_hits(self, hits: list[dict[str, Any]]) -> None:
        self._hits = hits
        self._hit_ranges = []
        self._selected_idx = 0 if hits else -1
        self._hovered_idx = -1

        txt = self.results_text
        txt.configure(state=tk.NORMAL)
        txt.delete("1.0", tk.END)

        for idx, hit in enumerate(hits):
            start = txt.index("end-1c")
            filename = hit.get("filename", "")
            ext = str(hit.get("ext", "")).lower()
            size_str = format_file_size(int(hit.get("size_bytes", 0)))
            mtime = _format_mtime(int(hit.get("mtime_ns", 0)))
            rel_path = hit.get("rel_path", "")

            txt.insert(tk.END, "  ", "filename")
            txt.insert(tk.END, f"{filename}  ", "filename")
            if ext:
                txt.insert(tk.END, f" {ext.upper()} ", _pill_tag_for_ext(ext))

            meta_parts = [part for part in (size_str, mtime) if part]
            if meta_parts:
                txt.insert(tk.END, "   " + " · ".join(meta_parts), "meta")
            txt.insert(tk.END, "\n")

            txt.insert(tk.END, f"  {rel_path}\n", "rel_path")

            fragments = hit.get("snippet") or []
            if fragments:
                txt.insert(tk.END, "  ", "snippet")
                for frag in fragments:
                    tag = "hit" if frag.get("hit") else "snippet"
                    txt.insert(tk.END, frag.get("text", ""), tag)
                txt.insert(tk.END, "\n")

            end = txt.index("end-1c")
            self._hit_ranges.append((start, end))

            if idx + 1 < len(hits):
                txt.insert(tk.END, "\n", "sep")
                txt.insert(tk.END, "─" * 100 + "\n", "sep")

        txt.configure(state=tk.DISABLED)
        self._apply_selection_highlight()

    def _apply_selection_highlight(self) -> None:
        txt = self.results_text
        txt.tag_remove("selected", "1.0", tk.END)
        if 0 <= self._selected_idx < len(self._hit_ranges):
            start, end = self._hit_ranges[self._selected_idx]
            txt.tag_add("selected", start, end)
            txt.see(start)

    def _apply_hover_highlight(self, idx: int) -> None:
        if idx == self._hovered_idx:
            return
        self._hovered_idx = idx
        txt = self.results_text
        txt.tag_remove("hover", "1.0", tk.END)
        if 0 <= idx < len(self._hit_ranges) and idx != self._selected_idx:
            start, end = self._hit_ranges[idx]
            txt.tag_add("hover", start, end)

    def _hit_index_at(self, x: int, y: int) -> int:
        pos = self.results_text.index(f"@{x},{y}")
        for idx, (start, end) in enumerate(self._hit_ranges):
            if self.results_text.compare(pos, ">=", start) and self.results_text.compare(pos, "<=", end):
                return idx
        return -1

    def _move_selection(self, delta: int) -> str:
        if not self._hits:
            return "break"
        self._selected_idx = max(0, min(len(self._hits) - 1, self._selected_idx + delta))
        self._apply_selection_highlight()
        return "break"

    def _on_result_motion(self, event: tk.Event) -> None:
        idx = self._hit_index_at(event.x, event.y)
        self.results_text.configure(cursor="hand2" if idx >= 0 else "arrow")
        self._apply_hover_highlight(idx)

    def _on_result_leave(self, _event: tk.Event) -> None:
        self.results_text.configure(cursor="arrow")
        self._apply_hover_highlight(-1)

    def _on_result_click(self, event: tk.Event) -> None:
        idx = self._hit_index_at(event.x, event.y)
        if idx >= 0:
            self._selected_idx = idx
            self._apply_selection_highlight()

    def _on_result_double_click(self, event: tk.Event) -> None:
        idx = self._hit_index_at(event.x, event.y)
        if idx >= 0:
            self._selected_idx = idx
            self._open_selected()

    def _on_result_right_click(self, event: tk.Event) -> None:
        idx = self._hit_index_at(event.x, event.y)
        if idx >= 0:
            self._selected_idx = idx
            self._apply_selection_highlight()
            self.context_menu.tk_popup(event.x_root, event.y_root)

    def _selected_path(self) -> str | None:
        if 0 <= self._selected_idx < len(self._hits):
            return str(self._hits[self._selected_idx].get("abs_path", "")) or None
        return None

    def _open_selected(self) -> None:
        path = self._selected_path()
        if not path:
            return
        try:
            _open_in_os(path)
        except OSError as exc:
            messagebox.showerror("Open Failed", f"Could not open {path}:\n{exc}")

    def _reveal_selected(self) -> None:
        path = self._selected_path()
        if not path:
            return
        try:
            _reveal_in_explorer(path)
        except OSError as exc:
            messagebox.showerror("Reveal Failed", f"Could not reveal {path}:\n{exc}")

    def _copy_selected_path(self) -> None:
        path = self._selected_path()
        if not path:
            return
        self.root.clipboard_clear()
        self.root.clipboard_append(path)
        self.status_var.set(f"Copied path: {path}")

    def _on_close(self) -> None:
        self._closing = True
        for job in (self._poll_job, self._debounce_job):
            if job is not None:
                try:
                    self.root.after_cancel(job)
                except tk.TclError:
                    pass
        try:
            self.config_data["geometry"] = self.root.geometry()
            save_config(self.config_data)
        except OSError:
            pass
        self.worker.shutdown()
        self.root.destroy()


def run_app() -> None:
    _enable_windows_dpi_awareness()
    root = tk.Tk()
    HanapApp(root)
    root.mainloop()
