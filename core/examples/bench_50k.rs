use hanap_core::index::SearchIndex;
use rayon::prelude::*;
use std::fs;
use std::path::Path;
use std::time::{Instant, UNIX_EPOCH};
use tempfile::tempdir;

const DOC_COUNT: usize = 50_000;
const HEAP_BYTES: usize = 128 * 1024 * 1024;
const EXTS: &[&str] = &["pdf", "docx", "xlsx", "pptx", "txt", "md", "csv", "json", "log"];

const TERMS: &[&str] = &[
    "contract", "indemnity", "arbitration", "jurisdiction", "warranty", "confidential",
    "termination", "invoice", "quarterly", "revenue", "budget", "forecast",
    "thesis", "methodology", "hypothesis", "bibliography", "abstract", "manila",
    "compliance", "liability", "dividend", "settlement", "disclosure", "protocol",
    "milestone", "amendment", "schedule", "appendix", "obligation", "governance",
];

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size_bytes(&p);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn synth_body(i: usize) -> String {
    let t1 = TERMS[i % TERMS.len()];
    let t2 = TERMS[(i * 7 + 3) % TERMS.len()];
    let t3 = TERMS[(i * 13 + 5) % TERMS.len()];
    let t4 = TERMS[(i * 17 + 11) % TERMS.len()];
    let clause = if i % 47 == 0 {
        "force majeure"
    } else if i % 31 == 0 {
        "liquidated damages"
    } else {
        "standard provisions"
    };
    let rare = if i % 1000 == 0 { " xanadu_needle" } else { "" };
    format!(
        "Document {i} overview: This record covers {t1}, {t2}, and {t3} with {clause}. \
         Further analysis addresses {t4} reporting requirements across regional offices. \
         All signatories reviewed section {} and approved the revised summary for archive.{rare}",
        (i % 24) + 1
    )
}

fn main() {
    let store = tempdir().expect("tempdir for index");
    let index = SearchIndex::open_or_create(store.path()).expect("open_or_create");
    let now_ns = UNIX_EPOCH.elapsed().map(|d| d.as_nanos() as u64).unwrap_or(0);

    println!("Indexing {DOC_COUNT} synthetic documents across 9 extensions...");
    let idx_start = Instant::now();
    let mut writer = index.writer(HEAP_BYTES).expect("writer");

    let chunk_size = 5_000;
    for start in (0..DOC_COUNT).step_by(chunk_size) {
        let end = (start + chunk_size).min(DOC_COUNT);
        let docs: Vec<(String, String, String, &'static str, String)> = (start..end)
            .into_par_iter()
            .map(|i| {
                let ext = EXTS[i % EXTS.len()];
                let filename = format!("doc_{i:05}_{}.{ext}", TERMS[i % TERMS.len()]);
                let rel_path = format!("folder_{:02}/{filename}", i % 50);
                let abs_path = format!("C:\\SyntheticDocs\\folder_{:02}\\{filename}", i % 50);
                let body = synth_body(i);
                (rel_path, abs_path, filename, ext, body)
            })
            .collect();

        for (rel_path, abs_path, filename, ext, body) in &docs {
            index.add_document(
                &writer,
                rel_path,
                abs_path,
                filename,
                ext,
                now_ns,
                body.len() as u64,
                body,
            );
        }
    }

    writer.commit().expect("commit");
    index.reload().expect("reload");
    let idx_secs = idx_start.elapsed().as_secs_f64();
    let store_mb = dir_size_bytes(store.path()) as f64 / (1024.0 * 1024.0);
    println!(
        "Indexed {} docs in {:.2}s ({:.0} docs/sec) | Index Store size: {:.2} MB",
        index.doc_count(),
        idx_secs,
        index.doc_count() as f64 / idx_secs,
        store_mb
    );

    // Representative warm query suite (single term, multi-term, phrase, exclusion, filtered, rare).
    let queries: Vec<(&str, Vec<String>)> = vec![
        ("contract", vec![]),
        ("indemnity", vec![]),
        ("arbitration", vec![]),
        ("xanadu_needle", vec![]),
        ("contract liability", vec![]),
        ("budget forecast", vec![]),
        ("thesis methodology", vec![]),
        ("\"force majeure\"", vec![]),
        ("\"liquidated damages\"", vec![]),
        ("contract -archive", vec![]),
        ("indemnity", vec!["pdf".into()]),
        ("revenue", vec!["xlsx".into()]),
        ("hypothesis", vec!["docx".into()]),
        ("compliance", vec!["txt".into(), "md".into(), "csv".into(), "json".into(), "log".into()]),
        ("\"force majeure\" contract", vec!["pdf".into()]),
        ("quarterly dividend", vec![]),
        ("manila governance", vec![]),
        ("protocol milestone", vec![]),
        ("disclosure amendment", vec![]),
        ("warranty termination", vec![]),
    ];

    // Warm up mmap pages once.
    for (q, exts) in &queries {
        let _ = index.search(q, exts, 50).expect("warmup search");
    }

    let mut latencies_ms = Vec::with_capacity(100);
    for round in 0..5 {
        for (q, exts) in &queries {
            let t0 = Instant::now();
            let res = index.search(q, exts, 50).expect("bench search");
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if round == 0 && *q == "xanadu_needle" {
                assert_eq!(res.total, 50, "expected 50 rare matches");
            }
            latencies_ms.push(ms);
        }
    }

    latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = percentile(&latencies_ms, 0.50);
    let p95 = percentile(&latencies_ms, 0.95);
    let p99 = percentile(&latencies_ms, 0.99);
    let max = *latencies_ms.last().unwrap();

    println!(
        "Warm search over {} docs ({} queries): p50 = {:.2} ms | p95 = {:.2} ms | p99 = {:.2} ms | max = {:.2} ms",
        index.doc_count(),
        latencies_ms.len(),
        p50,
        p95,
        p99,
        max
    );

    assert!(
        p95 < 10.0,
        "BENCHMARK FAILED: p95 latency {p95:.2} ms exceeded 10.0 ms target"
    );
    println!("PASS: p95 {p95:.2} ms < 10.0 ms target");
}
