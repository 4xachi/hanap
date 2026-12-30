use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use tempfile::tempdir;

fn send(stdin: &mut ChildStdin, payload: Value) {
    let line = format!("{}\n", serde_json::to_string(&payload).unwrap());
    stdin.write_all(line.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

fn recv_json(reader: &mut BufReader<impl std::io::Read>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0, "unexpected EOF from worker stdout");
    serde_json::from_str::<Value>(line.trim()).unwrap_or_else(|e| {
        panic!("non-JSON output on worker stdout: {line:?} ({e})");
    })
}

fn wait_for_event(reader: &mut BufReader<impl std::io::Read>, name: &str) -> Value {
    loop {
        let msg = recv_json(reader);
        if msg["type"] == "event" && msg["event"] == name {
            return msg;
        }
    }
}

fn wait_for_response(reader: &mut BufReader<impl std::io::Read>, id: u64) -> Value {
    loop {
        let msg = recv_json(reader);
        if msg["type"] == "response" && msg["id"] == id {
            return msg;
        }
    }
}

#[test]
fn worker_protocol_end_to_end_lifecycle() {
    let docs = tempdir().unwrap();
    let index_base = tempdir().unwrap();

    fs::write(
        docs.path().join("lease.txt"),
        "Commercial lease with force majeure termination clause.",
    )
    .unwrap();
    fs::write(docs.path().join("memo.md"), "Board memo on indemnity.").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_hanap-core"))
        .arg("serve")
        .env("HANAP_INDEX_BASE", index_base.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // Malformed JSON returns bad_request without crashing.
    stdin.write_all(b"{not-json}\n").unwrap();
    stdin.flush().unwrap();
    let bad = wait_for_response(&mut stdout, 0);
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["error"]["code"], "bad_request");

    // Missing folder returns folder_not_found.
    send(
        &mut stdin,
        serde_json::json!({"id": 1, "op": "open_folder", "path": docs.path().join("does-not-exist").to_string_lossy()}),
    );
    let missing = wait_for_response(&mut stdout, 1);
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"]["code"], "folder_not_found");

    // Open real folder and wait for initial index_done.
    send(
        &mut stdin,
        serde_json::json!({"id": 2, "op": "open_folder", "path": docs.path().to_string_lossy()}),
    );
    let opened = wait_for_response(&mut stdout, 2);
    assert_eq!(opened["ok"], true);
    assert_eq!(opened["data"]["folder_id"].as_str().unwrap().len(), 16);
    let done = wait_for_event(&mut stdout, "index_done");
    assert_eq!(done["data"]["indexed"], 2);
    assert_eq!(done["data"]["doc_count"], 2);

    // Search returns structured snippet and elapsed_ms.
    send(
        &mut stdin,
        serde_json::json!({"id": 3, "op": "search", "query": "\"force majeure\"", "exts": ["txt"], "limit": 20}),
    );
    let search_res = wait_for_response(&mut stdout, 3);
    assert_eq!(search_res["ok"], true);
    assert!(search_res["elapsed_ms"].as_f64().unwrap() >= 0.0);
    assert_eq!(search_res["data"]["total"], 1);
    assert_eq!(search_res["data"]["hits"][0]["filename"], "lease.txt");
    let snippet = search_res["data"]["hits"][0]["snippet"].as_array().unwrap();
    assert!(snippet.iter().any(|f| f["hit"] == true));

    // Modify file and trigger reindex.
    fs::write(
        docs.path().join("lease.txt"),
        "Updated lease featuring arbitration clause only.",
    )
    .unwrap();
    send(&mut stdin, serde_json::json!({"id": 4, "op": "reindex"}));
    let reidx_ack = wait_for_response(&mut stdout, 4);
    assert_eq!(reidx_ack["ok"], true);
    let reidx_done = wait_for_event(&mut stdout, "index_done");
    assert_eq!(reidx_done["data"]["updated"], 1);

    send(
        &mut stdin,
        serde_json::json!({"id": 5, "op": "search", "query": "arbitration", "exts": [], "limit": 20}),
    );
    let updated_res = wait_for_response(&mut stdout, 5);
    assert_eq!(updated_res["data"]["total"], 1);

    // Stats reflect open folder and doc count.
    send(&mut stdin, serde_json::json!({"id": 6, "op": "stats"}));
    let stats = wait_for_response(&mut stdout, 6);
    assert_eq!(stats["data"]["folder_open"], true);
    assert_eq!(stats["data"]["doc_count"], 2);

    // GetDocument returns full extracted body for indexed file and not_found otherwise.
    send(
        &mut stdin,
        serde_json::json!({"id": 9, "op": "get_document", "rel_path": "lease.txt"}),
    );
    let doc_res = wait_for_response(&mut stdout, 9);
    assert_eq!(doc_res["ok"], true);
    assert!(doc_res["data"]["body"]
        .as_str()
        .unwrap()
        .contains("arbitration clause"));

    send(
        &mut stdin,
        serde_json::json!({"id": 10, "op": "get_document", "rel_path": "missing.txt"}),
    );
    let missing_doc = wait_for_response(&mut stdout, 10);
    assert_eq!(missing_doc["ok"], false);
    assert_eq!(missing_doc["error"]["code"], "not_found");

    // Cancel and clean shutdown.
    send(&mut stdin, serde_json::json!({"id": 7, "op": "cancel_index"}));
    assert_eq!(wait_for_response(&mut stdout, 7)["ok"], true);

    send(&mut stdin, serde_json::json!({"id": 8, "op": "shutdown"}));
    assert_eq!(wait_for_response(&mut stdout, 8)["ok"], true);

    let status = child.wait().unwrap();
    assert!(status.success(), "expected exit 0, got {status}");
}
