use crate::index::{SearchMode, SearchOptions};
use crate::workspace::WorkspaceManager;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::time::Instant;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Zero-config local stdio Model Context Protocol (MCP) server for Claude Desktop, Cursor, Antigravity, and Codex.
/// stdout carries strictly JSON-RPC 2.0 lines; all logs go to stderr.
pub fn run_mcp_server() -> io::Result<()> {
    let mgr = WorkspaceManager::open_default();
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(err) => {
                eprintln!("hanap mcp stdin error: {err}");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no `id` and expect no reply.
        if id.is_none() || method.starts_with("notifications/") {
            continue;
        }
        let id_val = id.unwrap();

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "hanap",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "tools": tool_definitions()
                }
            }),
            "tools/call" => handle_tool_call(&mgr, id_val, &params),
            _ => json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        writeln!(stdout, "{}", serde_json::to_string(&resp).unwrap())?;
        stdout.flush()?;
    }

    Ok(())
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "search_documents",
            "description": "Sub-millisecond offline full-text search across indexed local folders (PDF, DOCX, XLSX, PPTX, ODT, RTF, EPUB, EML, text, and OS-OCR scans). Returns ranked hits with exact page/sheet/slide citations and format facet counts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (supports \"exact phrase\", -exclude, ext:pdf, path:dir, modified:7d, size:>1mb)" },
                    "workspace": { "type": "string", "description": "Optional workspace ID to scope search" },
                    "exts": { "type": "array", "items": { "type": "string" }, "description": "Optional file extensions filter" },
                    "modified_days": { "type": "integer", "description": "Only include files modified within N days" },
                    "mode": { "type": "string", "enum": ["normal", "fuzzy", "regex"] },
                    "limit": { "type": "integer", "default": 20 }
                },
                "required": ["query"]
            }
        },
        {
            "name": "read_document_section",
            "description": "Read the extracted text, section coordinates, and citation string of an indexed local document.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "rel_path": { "type": "string" },
                    "workspace": { "type": "string" },
                    "max_chars": { "type": "integer", "default": 12000 }
                },
                "required": ["rel_path"]
            }
        },
        {
            "name": "list_workspaces",
            "description": "List all configured Hanap local folders, doc counts, and OCR status.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "index_status",
            "description": "Inspect skipped, no-text, and OCR-pending files with exact reasons.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string" }
                }
            }
        }
    ])
}

fn handle_tool_call(mgr: &WorkspaceManager, id: Value, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    let result_json = match name {
        "search_documents" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_owned();
            let ws = args.get("workspace").and_then(Value::as_str);
            let exts: Vec<String> = args
                .get("exts")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            let modified_days = args.get("modified_days").and_then(Value::as_u64);
            let mode = match args.get("mode").and_then(Value::as_str) {
                Some("fuzzy") => SearchMode::Fuzzy,
                Some("regex") => SearchMode::Regex,
                _ => SearchMode::Normal,
            };
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let t0 = Instant::now();
            match mgr.search_all(
                ws,
                &SearchOptions {
                    query,
                    exts,
                    modified_days,
                    mode,
                    limit,
                    ..Default::default()
                },
            ) {
                Ok(res) => Ok(json!({
                    "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0,
                    "total": res.total,
                    "facets": res.facets,
                    "hits": res.hits,
                    "syntax_warning": res.syntax_warning
                })),
                Err(e) => Err(e.to_string()),
            }
        }
        "read_document_section" => {
            let rel = args.get("rel_path").and_then(Value::as_str).unwrap_or("");
            let ws = args.get("workspace").and_then(Value::as_str);
            let max_chars = args.get("max_chars").and_then(Value::as_u64).unwrap_or(12_000) as usize;
            match mgr.get_document(ws, rel) {
                Ok(Some(mut doc)) => {
                    if doc.body.chars().count() > max_chars {
                        doc.body = doc.body.chars().take(max_chars).collect();
                        doc.truncated = true;
                    }
                    Ok(json!(doc))
                }
                Ok(None) => Err(format!("Document not found: {rel}")),
                Err(e) => Err(e.to_string()),
            }
        }
        "list_workspaces" => Ok(json!({ "workspaces": mgr.list_statuses() })),
        "index_status" => {
            let ws = args.get("workspace").and_then(Value::as_str);
            Ok(json!({
                "workspaces": mgr.list_statuses(),
                "skipped_files": mgr.skipped_files(ws)
            }))
        }
        _ => Err(format!("Unknown tool: {name}")),
    };

    match result_json {
        Ok(val) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap() }]
            }
        }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "isError": true,
                "content": [{ "type": "text", "text": err }]
            }
        }),
    }
}
