<div align="center">

# Hanap

Ctrl+F for your entire folder. Offline full-text search across PDFs, Office files, and scans in under 10 ms.

[![CI](https://github.com/4xachi/hanap/actions/workflows/ci.yml/badge.svg)](https://github.com/4xachi/hanap/actions/workflows/ci.yml)
![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)
![Binary: 9.93 MB](https://img.shields.io/badge/binary-9.93%20MB-2ea44f.svg)
![Search p95: 8.38 ms](https://img.shields.io/badge/50k%20docs%20p95-8.38%20ms-orange.svg)
![OCR: 0 MB download](https://img.shields.io/badge/OCR-0%20MB%20download-6e56cf.svg)

[Quick start](#quick-start) · [What makes it different](#what-makes-it-different) · [CLI and MCP](#use-it-from-the-terminal-or-with-ai-agents) · [How it compares](#how-hanap-compares) · [Benchmarks](#benchmarks)

</div>

You know a clause, invoice number, or quote sits somewhere inside 400 PDFs, Word docs, and spreadsheets. Windows Search misses half your file contents. Everything finishes filenames in an instant and stalls when reading inside files. Older desktop indexers ask for Java or drag once a folder grows past a few thousand documents.

Hanap ("search" in Filipino) fixes that with one 9.93 MB Rust binary (`hanap.exe`) that ships a native desktop window, a CLI, and a local MCP server. You do not need Python, Java, a browser install, or a model download. Nothing leaves your machine.

```text
> hanap search "\"force majeure\" -draft"

3 hits in 2.41 ms
  C:\Docs\Contracts\master_services_2025.pdf [p. 14]
    ...neither party shall be liable for delays caused by force majeure events...
  C:\Docs\Finance\q4_vendor_review.xlsx [Sheet "Summary"]
    ...force majeure contingency reserve approved for regional suppliers...
  C:\Docs\Board\annual_update.pptx [Slide 7 · Notes]
    ...remind legal to verify the updated force majeure notice window...
```

*(Example output format from `hanap search`, which prints exact page, sheet, and slide coordinates alongside matching excerpts.)*

## Quick start

```powershell
git clone https://github.com/4xachi/hanap.git
cd hanap

cargo build --release --manifest-path core/Cargo.toml
.\core\target\release\hanap.exe
```

Prebuilt binaries are configured to publish on GitHub Releases when tagged. If you prefer the older Python standard-library fallback UI, run `python -m ui` (or `python -m ui --tk` for `tkinter`).

Two optional environment variables control paths: `HANAP_INDEX_BASE` moves index stores and workspace config (defaults to `%LOCALAPPDATA%\hanap\indexes` on Windows), and `HANAP_CORE_BIN` points the Python fallback at a custom binary.

## What makes it different

### Press `Alt+Space`, search everywhere

Drag one or more folders onto the window or click `+` next to Folders. Hanap tracks them as workspaces and runs a debounced background file watcher (`notify`) so new, edited, and deleted files stay in sync without manual clicks.

Queries match all words by default and fold diacritics, so `cafe` finds `café`. As you type, the trailing word also matches prefixes. You can mix exact phrases (`"force majeure"`), exclusions (`contract -draft`), and inline directives (`ext:pdf`, `path:contracts`, `modified:7d`, `size:>1mb`), or switch modes between `Std`, `Fuzzy` (1-edit typo tolerance), and `.*` (regex with inline syntax warnings).

Format counts in the left rail come straight from Tantivy across every match in the index. Filter by modification date (`Any time`, `Past 7 days`, `Past 30 days`, `Past year`), sort by `Relevance`, `Newest`, `Largest`, or `Name`, and page through long result sets with `Load more`.

### Exact page, sheet, and slide citations

Search hits tell you *where* inside a file the match sits: `p. 14` in a PDF, `Sheet "Q4"` in a spreadsheet, or `Slide 7 · Notes` in a deck. Inside the reader pane, jump pills let you hop straight between sections, and `F3` / `Shift+F3` steps through every hit.

Click `Copy Quote` to grab the excerpt around your active `F3` match along with its filename and section label. Click `Export` in the top bar to save results as CSV or Markdown. Click the status text in the bottom bar to inspect skipped, no-text, and OCR-pending files with the exact reason for each.

### Scanned PDFs and screenshots with zero model downloads

Hanap indexes in two passes so normal files are searchable immediately:

1. Pass 1 walks folders in parallel, pulls embedded text, and indexes filenames for every file in the directory.
2. Pass 2 picks up scanned PDFs and, when enabled, images (`.png`, `.jpg`, `.jpeg`, `.webp`, `.bmp`, `.tif`, `.tiff`) in the background. On Windows it uses built-in WinRT OCR (`Windows.Data.Pdf` and `Windows.Media.Ocr`), which requires no external weights or setup. On macOS and Linux it falls back to `tesseract` if installed on `PATH`.

## Use it from the terminal or with AI agents

The same binary runs cleanly in scripts and CI:

```powershell
# Index a folder (add --ocr for scanned PDFs, --images for screenshots and photos)
hanap index C:\Users\You\Documents --ocr

# Search across indexed folders
hanap search "force majeure" --ext pdf --limit 20
hanap search indemnity --folder C:\Users\You\Contracts --sort newest --json
hanap search indemnty --fuzzy
hanap search "inv-[0-9]{4}" --regex

# Check workspaces, document counts, OCR queue, and skipped files
hanap status
hanap status --json
```

`hanap serve` keeps the legacy newline-delimited JSON worker protocol alive for the Python fallback UI.

### Connect Claude Desktop, Cursor, Antigravity, or Codex

Point your MCP client at `hanap mcp` and give local AI assistants millisecond search over your PDFs, spreadsheets, and notes with exact page citations and zero cloud uploads or vector database setup:

```json
{
  "mcpServers": {
    "hanap": {
      "command": "C:\\path\\to\\hanap.exe",
      "args": ["mcp"]
    }
  }
}
```

Four tools are exposed over stdio JSON-RPC 2.0:

- `search_documents` queries indexed folders with optional `workspace`, `exts`, `modified_days`, `mode` (`normal`, `fuzzy`, `regex`), and `limit`, returning page, sheet, or slide citations and format facets.
- `read_document_section` reads extracted text, section coordinates, and citation info for an indexed file by `rel_path` (optional `workspace`, `max_chars`).
- `list_workspaces` returns configured folders, document counts, and OCR status.
- `index_status` lists skipped, no-text, and OCR-pending files with reasons.

## How Hanap compares

| Feature | Hanap | Windows Search | Everything | DocFetcher | ripgrep / rga |
| --- | --- | --- | --- | --- | --- |
| Offline full-text search | Yes | Partial (misses many file bodies) | Filename index; content scans disk | Yes | Yes (scans on each run) |
| PDF and Office text | Yes (`.docx`/`.pptx`/`.xlsx`/`.xls`/`.ods`/`.odt`/`.odp`) | Unreliable | No content index | Yes (Java) | Via adapters (`rga`) |
| Page, sheet, and slide citations | Yes | No | No | Partial | Line/page text only |
| Scanned PDF and image OCR | Built-in OS WinRT (0 MB download) | No | No | No | Optional external Tesseract |
| Single native binary | Yes (9.93 MB on Windows) | OS component | Yes | Requires JVM | Yes (CLI only) |
| Desktop UI and MCP server | Both included | OS search box | GUI + CLI | GUI only | CLI only |

## Benchmarks

Measured on Windows x64 with `cargo run --release --example bench_50k --manifest-path core/Cargo.toml`:

| Metric | Result |
| --- | --- |
| Release binary size (`hanap.exe`) | 9.93 MB |
| Documents indexed | 50,000 synthetic files across 9 extensions |
| Indexing time | 0.66 s (75,978 docs/sec) |
| Index store size | 9.79 MB |
| Warm search `p50` (100 queries, top 50 + snippets + facets) | 5.75 ms |
| Warm search `p95` | 8.38 ms (target: under 10.0 ms) |
| Warm search `p99` | 8.82 ms |
| Warm search `max` | 8.96 ms |

Short synthetic files index faster and compress smaller than multi-page PDFs or large Office decks. First-time indexing on a real archive takes longer depending on file size and PDF complexity, and later runs touch only changed files.

<details>
<summary>Supported formats and guardrails</summary>

Pass 1 extracts embedded text from:

- PDF (`.pdf`, per-page extraction with a 15-second per-file timeout guard)
- Word and OpenDocument text (`.docx` body, tables, headers, footers, footnotes, comments; `.odt`)
- Slides (`.pptx` slides, speaker notes, comments; `.odp`)
- Spreadsheets (`.xlsx`, `.xls`, `.xlsb`, `.ods`)
- Other documents and mail (`.rtf`, `.epub`, `.eml`, `.html`, `.htm`)
- Plain text, data, and logs (`.txt`, `.md`, `.csv`, `.tsv`, `.json`, `.log`, `.xml`, `.yaml`, `.yml`, `.toml`, with UTF-8, UTF-16LE, and Windows-1252 decoding)

Every other file in a watched folder is still indexed by filename. Hanap honors `.gitignore` and `.hanapignore` and skips `.git`, `node_modules`, `target`, `__pycache__`, `$Recycle.Bin`, and `System Volume Information`.

Corrupt, password-protected, oversized (over 50 MB), and locked files are skipped with a typed reason and listed in the status drawer instead of crashing the indexer. Extracted body text caps at 2 MB per file. Index stores live in OS app-data so Hanap never drops hidden folders inside OneDrive, Dropbox, or shared drives.

</details>

<details>
<summary>Keyboard shortcuts</summary>

- `Alt+Space` toggles window visibility from anywhere in the OS.
- `Ctrl+F` or `Ctrl+K` focuses the search box and selects all text.
- `Ctrl+B` toggles the left sidebar.
- `Ctrl+Shift+D` toggles light and dark themes.
- `Up` and `Down` move through search hits.
- `F3` and `Shift+F3` step through matches inside the reader pane.
- `Enter` opens the selected file in your default OS app.
- `Escape` closes menus and drawers, or clears the query.

Right-click any result to open it, reveal it in Explorer, or copy its full path.

</details>

<details>
<summary>Tests and project layout</summary>

```powershell
# Rust unit tests, extractors, WinRT OCR contract, watcher, CLI, MCP, and worker protocol
cargo test --manifest-path core/Cargo.toml

# 50,000-document warm search benchmark (release build)
cargo run --release --example bench_50k --manifest-path core/Cargo.toml

# Optional Python compatibility tests against hanap.exe
$env:HANAP_CORE_BIN = "core/target/release/hanap.exe"
python -m unittest discover -s ui/tests -v
```

```text
core/                 Rust crate (hanap-core) and single binary (hanap)
  src/extract/        PDF, OOXML, spreadsheets, ODF, EPUB, RTF, EML, plain text
  src/index.rs        Tantivy v2 schema, facets, directives, fuzzy/regex, sorting
  src/sync.rs         ignore-aware walker, incremental commits, Pass 1 sync
  src/workspace.rs    Multi-folder workspaces and debounced notify watcher
  src/ocr.rs          WinRT PDF/image OCR (Windows) and tesseract fallback
  src/gui.rs          tao + wry native WebView window, IPC, Alt+Space hotkey
  src/cli.rs          search, index, and status subcommands
  src/mcp.rs          Local stdio JSON-RPC 2.0 MCP server
ui/web/index.html     Offline single-file UI embedded into hanap via include_str!
ui/                   Optional Python stdlib fallback (HTTP/SSE and tkinter)
.github/workflows/    CI and release build workflows
```

</details>

## License

MIT. See [LICENSE](LICENSE).
