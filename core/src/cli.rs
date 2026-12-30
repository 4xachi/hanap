use crate::index::{SearchMode, SearchOptions, SortBy};
use crate::paths::{canonicalize_folder, folder_id};
use crate::workspace::WorkspaceManager;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mgr = WorkspaceManager::open_default();
    match args[0].as_str() {
        "index" => cmd_index(&mgr, &args[1..]),
        "search" => cmd_search(&mgr, &args[1..]),
        "status" => cmd_status(&mgr, &args[1..]),
        other => Err(format!("unknown cli subcommand: {other}")),
    }
}

fn cmd_index(mgr: &WorkspaceManager, args: &[String]) -> Result<(), String> {
    let Some(folder_arg) = args.iter().find(|a| !a.starts_with('-')) else {
        return Err("usage: hanap index <folder> [--ocr] [--images]".into());
    };
    let ocr_enabled = args.iter().any(|a| a == "--ocr");
    let ocr_images = args.iter().any(|a| a == "--images");

    let cfg = mgr.add_folder(Path::new(folder_arg), ocr_enabled, ocr_images)?;
    let cancel = AtomicBool::new(false);
    let summary = mgr.sync_workspace(&cfg.id, &cancel, |_| {})?;
    let ocr_done = if ocr_enabled {
        mgr.run_ocr_pass(&cfg.id)?
    } else {
        0
    };

    println!(
        "Indexed {} ({}): {} docs ({} new, {} updated, {} deleted, {} filename-only, {} no-text, {} skipped, {} ocr processed) in {:.0} ms",
        cfg.name,
        cfg.id,
        summary.doc_count,
        summary.indexed,
        summary.updated,
        summary.deleted,
        summary.filename_only,
        summary.no_text,
        summary.skipped,
        ocr_done,
        summary.elapsed_ms
    );
    Ok(())
}

fn cmd_search(mgr: &WorkspaceManager, args: &[String]) -> Result<(), String> {
    let mut query_parts = Vec::new();
    let mut exts = Vec::new();
    let mut folder: Option<String> = None;
    let mut mode = SearchMode::Normal;
    let mut sort = SortBy::Relevance;
    let mut limit = 20usize;
    let mut json_out = false;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--ext" if i + 1 < args.len() => {
                exts.push(args[i + 1].clone());
                i += 2;
            }
            "--folder" if i + 1 < args.len() => {
                folder = Some(args[i + 1].clone());
                i += 2;
            }
            "--limit" if i + 1 < args.len() => {
                limit = args[i + 1].parse().unwrap_or(20);
                i += 2;
            }
            "--sort" if i + 1 < args.len() => {
                sort = match args[i + 1].to_ascii_lowercase().as_str() {
                    "newest" => SortBy::Newest,
                    "largest" => SortBy::Largest,
                    "name" => SortBy::Name,
                    _ => SortBy::Relevance,
                };
                i += 2;
            }
            "--fuzzy" => {
                mode = SearchMode::Fuzzy;
                i += 1;
            }
            "--regex" => {
                mode = SearchMode::Regex;
                i += 1;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            other => {
                query_parts.push(other.to_owned());
                i += 1;
            }
        }
    }

    let query = query_parts.join(" ");
    if query.trim().is_empty() {
        return Err("usage: hanap search <query> [--ext pdf] [--folder <path>] [--fuzzy|--regex] [--limit 20] [--json]".into());
    }

    let ws_filter = folder.as_deref().map(|f| {
        canonicalize_folder(Path::new(f))
            .map(|p| folder_id(&p))
            .unwrap_or_else(|_| f.to_owned())
    });

    let t0 = Instant::now();
    let res = mgr
        .search_all(
            ws_filter.as_deref(),
            &SearchOptions {
                query,
                exts,
                mode,
                sort,
                limit,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if json_out {
        let payload = serde_json::json!({
            "elapsed_ms": elapsed_ms,
            "total": res.total,
            "facets": res.facets,
            "hits": res.hits,
            "syntax_warning": res.syntax_warning,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap());
        return Ok(());
    }

    println!("{} hits in {:.2} ms", res.total, elapsed_ms);
    for hit in res.hits {
        let loc = hit
            .section_label
            .as_deref()
            .map(|s| format!(" [{s}]"))
            .unwrap_or_default();
        println!("  {}{loc}", hit.abs_path);
        let snip: String = hit.snippet.iter().map(|f| f.text.as_str()).collect();
        if !snip.is_empty() {
            println!("    {}", snip.trim());
        }
    }
    Ok(())
}

fn cmd_status(mgr: &WorkspaceManager, args: &[String]) -> Result<(), String> {
    let json_out = args.iter().any(|a| a == "--json");
    let statuses = mgr.list_statuses();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&statuses).unwrap());
        return Ok(());
    }
    if statuses.is_empty() {
        println!("No workspaces indexed yet. Run `hanap index <folder>` or launch `hanap`.");
        return Ok(());
    }
    for s in statuses {
        println!(
            "{} ({}) — {} docs | {} ocr pending | {} skipped\n  {}",
            s.name, s.id, s.doc_count, s.ocr_pending, s.skipped, s.path
        );
    }
    Ok(())
}
