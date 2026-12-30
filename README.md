# Hanap

Hanap ("search" in Filipino) works like Ctrl+F across an entire folder. Point it at a directory on your machine, let it index the text inside your files once, and search through everything offline with highlighted snippets in a few milliseconds.

Windows Search frequently skips text inside PDFs and Office files, and older desktop tools like DocFetcher tend to drag once a folder grows past a few thousand documents. Hanap keeps a Rust `tantivy` search index warm in memory and pairs it with a lightweight desktop window built using only the Python standard library. Nothing leaves your computer.

## Who this is for

If your work lives inside nested folders of documents, opening files one by one gets old fast. Typical ways people use Hanap:

- Searching legal or contract folders for an exact clause like `"force majeure"` or `"liquidated damages"`, while filtering out drafts with `-draft`.
- Digging through hundreds of saved PDFs, thesis drafts, and markdown notes to find where a citation or method was mentioned.
- Tracking down a vendor name, invoice number, or figure buried inside `.xlsx` spreadsheets or `.pptx` slide decks.
- Filtering local logs, CSV exports, JSON configs, and `.txt` notes without setting up a separate search tool or uploading files anywhere.

## Quick start

You need a Rust toolchain (`cargo`) and Python 3. No `pip install` is required. On Windows (and anywhere Chrome, Edge, or Brave is installed), Hanap opens in a standalone app window with no browser tabs or address bar. Pass `--tk` if you want the older `tkinter` window instead.

```powershell
git clone https://github.com/4xachi/hanap.git
cd hanap

# Build the Rust worker once in release mode
cargo build --release --manifest-path core/Cargo.toml

# Launch Hanap
python -m ui
```

Two optional environment variables let you override paths:

- `HANAP_CORE_BIN` points to a custom `hanap-core` binary location.
- `HANAP_INDEX_BASE` sets where per-folder indexes are stored.

## Using Hanap

Click the folder picker in the top bar (or the button on the start screen) and select any local directory. Hanap remembers your last ten folders in the dropdown and checks them incrementally on open, so files whose modification time and size did not change are skipped completely.

You can filter by format using the tabs (`All`, `PDF`, `DOCX`, `XLSX`, `PPTX`, `Text`). Queries match all words by default, support exact phrases inside double quotes (`"force majeure"`), and exclude words with a leading minus (`contract -draft`). Partial syntax like an unclosed quote while you are still typing is parsed leniently so the UI stays quiet instead of throwing errors.

Keyboard shortcuts and mouse actions:

- `Ctrl+F` or `Ctrl+K` focuses the search box and selects all text.
- `Escape` closes an open menu or clears the query.
- `Up` and `Down` move through search hits.
- `Enter` or double-click opens the selected file in your default OS app.
- Right-click opens a menu to open the file, reveal it in Explorer, or copy its full path.
- `Ctrl+Shift+D` toggles light and dark themes.
- `Re-index` refreshes the current folder on demand, and switches to `Cancel` while a sync is running.

Cancelling a sync rolls back uncommitted writes, leaving the previous index intact.

## Supported formats and v1 limits

Hanap indexes `.pdf` (text-based via `pdf-extract`), `.docx` and `.pptx` (zip + streaming XML), `.xlsx` (`calamine`), and plain text files (`.txt`, `.md`, `.csv`, `.json`, `.log`). It ignores `.git`, `node_modules`, `target`, `__pycache__`, and system recycle folders by default.

A few deliberate limits keep v1 small and reliable:

- There is no OCR for scanned or image-only PDFs. If a PDF yields no extractable text, Hanap skips it from body search and counts it under "no text" in the status bar.
- Corrupt, encrypted, binary (NUL-heavy), and oversized files (over 50 MB) are skipped and counted instead of crashing the indexer. Extracted body text is capped at 2 MB per file so one huge log file does not bloat the index.
- There is no background file watcher yet. Changes made outside Hanap show up the next time you open the folder or click `Re-index`.
- Legacy binary Office formats (`.doc`, `.xls`, `.ppt`) are not supported.
- Files stay untouched. Index stores live in OS app-data (`%LOCALAPPDATA%\hanap\indexes\<folder-id>` on Windows), so Hanap never drops hidden folders into your OneDrive, Dropbox, or shared drives.

## How it works

Hanap runs as two small processes:

1. `hanap-core serve` (Rust) walks the folder, extracts text in parallel with Rayon, updates a Tantivy index and JSON manifest incrementally, and keeps Tantivy's `IndexReader` warm in RAM. It talks over newline-delimited JSON on `stdin`/`stdout`, with diagnostic logs restricted to `stderr`. Reads stay responsive even while a sync is running on a background thread.
2. `ui/` (Python stdlib only) serves a single offline HTML/CSS/JS interface from `127.0.0.1` on an ephemeral port using `ThreadingHTTPServer`, pushes sync progress over Server-Sent Events, and opens the UI in a standalone Chromium `--app` window with its own profile directory. If you pass `--tk`, it runs the fallback `tkinter` window directly against the same Rust worker.

The Python layer has zero third-party dependencies, so it works cleanly on Python 3.15 without compiled wheel issues.

## Benchmark

Measured on Windows with `cargo run --release --example bench_50k --manifest-path core/Cargo.toml`:

| Metric | Result |
| --- | --- |
| Documents indexed | 50,000 synthetic files across all 9 extensions (~40 words each) |
| Indexing time | 0.26 s (189,831 docs/sec) |
| Index store size | 7.69 MB |
| Warm search `p50` (100 queries, top 50 + snippets) | 0.54 ms |
| Warm search `p95` | 0.96 ms (target: under 10 ms) |
| Warm search `p99` | 1.06 ms |
| Warm search `max` | 1.08 ms |

Short synthetic documents index much faster and compress smaller than multi-page PDFs or large Word files, so real folders take longer on the very first sync. Subsequent opens only re-read files that changed.

## Tests

```powershell
# Rust unit tests, extractor contract tests, Tantivy sync/search tests, and NDJSON worker tests
cargo test --manifest-path core/Cargo.toml

# Python client, stale-response filtering, crash recovery, HTTP server, and config tests
python -m unittest discover -s ui/tests -v

# 50,000-document warm search benchmark (release build)
cargo run --release --example bench_50k --manifest-path core/Cargo.toml
```

## Project layout

```text
core/   Rust crate (hanap-core): extractors, manifest diff, Tantivy index, NDJSON worker, tests, bench_50k
ui/     Python stdlib package: worker client, config, local HTTP/SSE server, offline web UI, tkinter fallback
```
