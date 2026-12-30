#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("gui") => {
            if let Err(err) = hanap_core::gui::run_gui() {
                eprintln!("hanap gui fatal error: {err}");
                std::process::exit(1);
            }
        }
        Some("search") | Some("index") | Some("status") => {
            if let Err(err) = hanap_core::cli::run_cli(&args) {
                eprintln!("hanap: {err}");
                std::process::exit(1);
            }
        }
        Some("mcp") => {
            if let Err(err) = hanap_core::mcp::run_mcp_server() {
                eprintln!("hanap mcp fatal error: {err}");
                std::process::exit(1);
            }
        }
        Some("serve") => {
            if let Err(err) = hanap_core::protocol::run_stdio_worker() {
                eprintln!("hanap serve fatal error: {err}");
                std::process::exit(1);
            }
        }
        Some("--version") | Some("-V") => {
            println!("hanap {}", env!("CARGO_PKG_VERSION"));
        }
        Some("--help") | Some("-h") | Some("help") => {
            println!(
                "hanap {} — Offline full-text search workbench\n\n\
                 USAGE:\n  \
                   hanap [gui]                              Launch native desktop app\n  \
                   hanap search <query> [options]           Search indexed workspaces\n  \
                   hanap index <folder> [--ocr] [--images]  Index a folder (Pass 1 + optional OCR)\n  \
                   hanap status                             List workspaces and index counts\n  \
                   hanap mcp                                Run local stdio MCP server\n  \
                   hanap serve                              Run legacy NDJSON worker\n\n\
                 SEARCH OPTIONS:\n  \
                   --ext <ext>     Filter by extension (repeatable)\n  \
                   --folder <path> Scope search to a specific folder\n  \
                   --fuzzy         Enable 1-edit typo tolerance\n  \
                   --regex         Interpret query as regex\n  \
                   --sort <mode>   relevance | newest | largest | name\n  \
                   --limit <n>     Max results (default 20)\n  \
                   --json          Output structured JSON",
                env!("CARGO_PKG_VERSION")
            );
        }
        Some(other) => {
            let _ = io::Write::write_all(
                &mut io::stderr(),
                format!("unknown command: {other}\nrun `hanap --help` for usage\n").as_bytes(),
            );
            std::process::exit(2);
        }
    }
}
