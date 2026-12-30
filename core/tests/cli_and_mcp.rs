use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use tempfile::tempdir;

#[test]
fn cli_index_search_and_mcp_server_end_to_end() {
    let base = tempdir().unwrap();
    let docs = tempdir().unwrap();
    fs::write(
        docs.path().join("msa.txt"),
        "Master Services Agreement containing force majeure provisions in Manila.",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_hanap");

    // 1. CLI `hanap index`
    let idx_out = Command::new(bin)
        .args(["index", &docs.path().to_string_lossy()])
        .env("HANAP_INDEX_BASE", base.path())
        .output()
        .unwrap();
    assert!(idx_out.status.success(), "index failed: {}", String::from_utf8_lossy(&idx_out.stderr));

    // 2. CLI `hanap search --json`
    let search_out = Command::new(bin)
        .args(["search", "force", "majeure", "--json"])
        .env("HANAP_INDEX_BASE", base.path())
        .output()
        .unwrap();
    assert!(search_out.status.success());
    let parsed: Value = serde_json::from_slice(&search_out.stdout).unwrap();
    assert_eq!(parsed["total"], 1);
    assert_eq!(parsed["hits"][0]["filename"], "msa.txt");

    // 3. MCP stdio server (`hanap mcp`)
    let mut child = Command::new(bin)
        .arg("mcp")
        .env("HANAP_INDEX_BASE", base.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |v: Value| {
        writeln!(stdin, "{}", serde_json::to_string(&v).unwrap()).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(line.trim()).unwrap()
    };

    let init = send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "hanap");

    let list = send(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}));
    assert!(list["result"]["tools"].as_array().unwrap().len() >= 4);

    let call = send(serde_json::json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"search_documents","arguments":{"query":"majeure"}}
    }));
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["total"], 1);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}
