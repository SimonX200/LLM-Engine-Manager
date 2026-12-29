//! MCP stdio door semantics (§12.1/§12.5) driven through the real `lem mcp` binary:
//! initialize, tools/list, tools/call happy + unknown tool (isError), method-not-found,
//! and ignored non-request lines. Production `mcp.rs` is left untouched (task rule: no
//! production-code changes); this test exercises the shipped wire path end-to-end.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

struct TempDir {
    path: PathBuf,
}
impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("lem-mcp-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn lem_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lem")
}

fn setup(tag: &str) -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new(tag);
    let store = tmp.path().join("store");
    let artifacts = tmp.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let out = Command::new(lem_bin())
        .args(["store", "init", "--store", store.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "lem store init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (tmp, store, artifacts)
}

fn run_mcp(store: &Path, artifacts: &Path, input: &str) -> Vec<serde_json::Value> {
    let mut child = Command::new(lem_bin())
        .args([
            "mcp",
            "--store",
            store.to_str().unwrap(),
            "--artifacts",
            artifacts.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lem mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().expect("lem mcp output");
    assert!(
        out.status.success(),
        "lem mcp exited {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON-RPC response line"))
        .collect()
}

#[test]
fn initialize_returns_protocol_version_capabilities_and_server_info() {
    let (_tmp, store, artifacts) = setup("init");
    let responses = run_mcp(
        &store,
        &artifacts,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n",
    );
    assert_eq!(responses.len(), 1);
    let resp = &responses[0];
    assert_eq!(resp["jsonrpc"], serde_json::json!("2.0"));
    assert_eq!(resp["id"], serde_json::json!(1));
    assert_eq!(resp["result"]["protocolVersion"], serde_json::json!("2024-11-05"));
    assert_eq!(resp["result"]["capabilities"]["tools"], serde_json::json!({}));
    assert_eq!(resp["result"]["serverInfo"]["name"], serde_json::json!("lem"));
    assert_eq!(
        resp["result"]["serverInfo"]["version"],
        serde_json::json!(env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn tools_list_returns_the_three_registry_tools_with_schemas() {
    let (_tmp, store, artifacts) = setup("list");
    let responses = run_mcp(
        &store,
        &artifacts,
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    assert_eq!(responses.len(), 1);
    let resp = &responses[0];
    assert_eq!(resp["jsonrpc"], serde_json::json!("2.0"));
    assert_eq!(resp["id"], serde_json::json!(2));
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["engines.list", "config.get", "logs.search"]);
    let table = lem_registry::tools();
    assert_eq!(tools.len(), table.len(), "every registry tool must be rendered");
    let expected_keys = [
        "cost_class",
        "description",
        "example",
        "inputSchema",
        "mutating",
        "name",
        "output_schema",
        "requires_role",
    ];
    for (t, expected) in tools.iter().zip(&table) {
        let obj = t.as_object().expect("MCP tool object");
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, expected_keys.to_vec(), "MCP tool must carry all 8 ToolRecord fields: {t}");
        assert!(!t["description"].as_str().unwrap_or("").is_empty());
        assert!(t["inputSchema"].is_object(), "inputSchema missing: {t}");
        // §12.5: MCP tools/list carries the SAME full ToolRecord payload; inputSchema is the
        // only dialect re-key (input_schema -> inputSchema), other serde field names stay.
        assert_eq!(t["name"], serde_json::json!(expected.name));
        assert_eq!(t["description"], serde_json::json!(expected.description));
        assert_eq!(t["inputSchema"], expected.input_schema);
        assert_eq!(t["output_schema"], expected.output_schema);
        assert_eq!(t["mutating"], serde_json::json!(expected.mutating));
        assert_eq!(t["cost_class"], serde_json::json!(expected.cost_class));
        assert_eq!(t["requires_role"], serde_json::json!(expected.requires_role));
        assert_eq!(t["example"], serde_json::json!(expected.example));
        assert!(t.get("input_schema").is_none(), "MCP must re-key inputSchema: {t}");
    }
}

#[test]
fn tools_call_happy_path_returns_result_text_with_is_error_false() {
    let (_tmp, store, artifacts) = setup("call-ok");
    let toml = "bridge = \"demo-bridge\"\n";
    let bridge_dir = store.join("bridges").join("demo-bridge");
    std::fs::create_dir_all(&bridge_dir).unwrap();
    std::fs::write(bridge_dir.join("desired.toml"), toml).unwrap();
    let responses = run_mcp(
        &store,
        &artifacts,
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"config.get\",\"arguments\":{\"bridge\":\"demo-bridge\"}}}\n",
    );
    assert_eq!(responses.len(), 1);
    let resp = &responses[0];
    assert_eq!(resp["id"], serde_json::json!(3));
    assert_eq!(resp["result"]["isError"], serde_json::json!(false));
    let content = resp["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], serde_json::json!("text"));
    let payload: serde_json::Value =
        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(resp["jsonrpc"], serde_json::json!("2.0"));
    assert_eq!(payload["bridge"], serde_json::json!("demo-bridge"));
    assert_eq!(payload["desired_toml"], serde_json::json!(toml));
    let rev = payload["revision"].as_str().unwrap();
    let expected_rev = lem_proto::sha256_hex(toml.as_bytes())[..16].to_string();
    assert_eq!(rev, expected_rev, "revision must be sha256(desired_toml)[:16]");
}

#[test]
fn tools_call_unknown_tool_sets_is_error_true_and_documented_error_record() {
    let (_tmp, store, artifacts) = setup("call-unknown");
    let responses = run_mcp(
        &store,
        &artifacts,
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"no.such.tool\",\"arguments\":{}}}\n",
    );
    assert_eq!(responses.len(), 1);
    let resp = &responses[0];
    assert_eq!(resp["jsonrpc"], serde_json::json!("2.0"));
    assert_eq!(resp["id"], serde_json::json!(4));
    assert_eq!(resp["result"]["isError"], serde_json::json!(true));
    let content = resp["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], serde_json::json!("text"));
    // mcp.rs error payload: documented error record {code,message,hint} (not ok/result wrapper).
    let err: serde_json::Value =
        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err.as_object().unwrap().len(), 3, "MCP error record is {{code,message,hint}}: {err}");
    assert_eq!(err["code"], serde_json::json!("unknown_tool"));
    assert!(err["message"].as_str().unwrap().contains("no.such.tool"));
    assert_eq!(err["hint"], serde_json::json!("see `lem tools list --json`"));
    assert!(err.get("ok").is_none());
}

#[test]
fn unknown_method_returns_jsonrpc_error_minus_32601() {
    let (_tmp, store, artifacts) = setup("method");
    let responses = run_mcp(
        &store,
        &artifacts,
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"resources/list\"}\n",
    );
    assert_eq!(responses.len(), 1);
    let resp = &responses[0];
    assert_eq!(resp["jsonrpc"], serde_json::json!("2.0"));
    assert_eq!(resp["id"], serde_json::json!(5));
    assert_eq!(resp["error"]["code"], serde_json::json!(-32601));
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap()
        .contains("method not found: resources/list"));
    assert!(resp.get("result").is_none());
}

#[test]
fn blank_invalid_and_notification_lines_are_ignored() {
    let (_tmp, store, artifacts) = setup("ignore");
    let input = concat!(
        "\n",
        "   \n",
        "not json\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"initialize\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":1}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"initialize\"}\n",
    );
    let responses = run_mcp(&store, &artifacts, input);
    assert_eq!(responses.len(), 1, "only the valid request may answer");
    assert_eq!(responses[0]["id"], serde_json::json!(6));
    assert_eq!(responses[0]["result"]["protocolVersion"], serde_json::json!("2024-11-05"));
}
