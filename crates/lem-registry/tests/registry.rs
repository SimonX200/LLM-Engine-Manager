//! lem-registry tests — integration tests moved verbatim out of the inline `mod tests` (T4c).
//! They drive the public tool surface (`call`/`render_*`/`tools`) + the byte-exact golden
//! fixtures under `tests/golden/`, so they live in the crate's `tests/` directory (cargo-test
//! harness `registry`). Test bodies are unchanged; only the `use` header is re-pointed.
use lem_proto::sha256_hex;
use lem_registry::{call, render_cli_help, render_json, render_mcp_tools_list, tools};
use lem_store::{artifact_path, put_artifact, Store};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lem-reg-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Byte-exact golden fixtures for the three renderings of the single tool table. On a
/// mismatch the test prints the first differing line (actual vs golden) instead of two
/// opaque digests; the sha256 pins stay so any drift still fails loudly.
const GOLDEN_JSON: &str = include_str!("../tests/golden/render_json.txt");

const GOLDEN_MCP_TOOLS_LIST: &str = include_str!("../tests/golden/render_mcp_tools_list.txt");

const GOLDEN_CLI_HELP: &str = include_str!("../tests/golden/render_cli_help.txt");

fn setup(tag: &str) -> (TempDir, Store, PathBuf) {
    let tmp = TempDir::new(tag);
    let store = Store::init(&tmp.path().join("store")).unwrap();
    let artifacts = tmp.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    (tmp, store, artifacts)
}

fn write_bridge(store: &Store, bridge: &str, toml: &str) -> String {
    let rel = format!("bridges/{bridge}/desired.toml");
    store.write_uncommitted(&rel, toml.as_bytes()).unwrap();
    store.commit_files(&[&rel], "bridge new: test fixture", "tester", "unit test")
        .unwrap();
    let rev = store.revision_of(&rel).unwrap();
    assert_eq!(rev, sha256_hex(toml.as_bytes())[..16].to_string());
    rel
}

fn tail_chars(s: &str) -> String {
    let mut tail: Vec<char> = s.chars().rev().take(8).collect();
    tail.reverse();
    tail.into_iter().collect()
}

fn first_diff_line(actual: &str, golden: &str) -> Option<String> {
    let a: Vec<&str> = actual.lines().collect();
    let g: Vec<&str> = golden.lines().collect();
    for i in 0..a.len().max(g.len()) {
        let av = a.get(i).copied();
        let gv = g.get(i).copied();
        if av != gv {
            return Some(format!(
                "line {}:\n    actual: {:?}\n    golden: {:?}",
                i + 1,
                av.unwrap_or("<missing line>"),
                gv.unwrap_or("<missing line>")
            ));
        }
    }
    if actual != golden {
        return Some(format!(
            "all lines match but trailing bytes differ (actual len {}, golden len {}; tails {:?} vs {:?})",
            actual.len(),
            golden.len(),
            tail_chars(actual),
            tail_chars(golden)
        ));
    }
    None
}

fn assert_render_matches_golden(name: &str, actual: &str, golden: &str, pin: &str) {
    assert_eq!(
        sha256_hex(golden.as_bytes()),
        pin,
        "{name}: golden fixture drifted from its pinned sha256 (update fixture+pin together)"
    );
    let actual_sha = sha256_hex(actual.as_bytes());
    if actual_sha != pin {
        let diff = first_diff_line(actual, golden)
            .unwrap_or_else(|| "identical lines but different trailing bytes".to_string());
        panic!(
            "{name}: rendering drifted from golden (pinned sha256 {pin})\n  first differing {diff}"
        );
    }
    assert_eq!(actual_sha, pin, "{name}: sha256 pin");
    assert_eq!(actual, golden, "{name}: byte-exact golden match");
}

#[test]
fn render_outputs_are_sha256_pinned() {
    // Pinned digests + golden fixtures of the three renderings of the single tool table.
    // A drift in any rendering (field drop, reorder, whitespace) fails with the first
    // differing line against golden instead of two opaque hashes.
    assert_render_matches_golden(
        "render_json (tools.json / lem tools list --json)",
        &render_json(),
        GOLDEN_JSON,
        "daf917b41c41239b24c844b3958547a6ed8a36c1deaf5a0a14f1df754bf85517",
    );
    assert_render_matches_golden(
        "render_mcp_tools_list (lem mcp tools/list)",
        &render_mcp_tools_list(),
        GOLDEN_MCP_TOOLS_LIST,
        "aa93789226aa59f7aab931a0b29d4577556cc390f4653dabf230a796dadc9b70",
    );
    assert_render_matches_golden(
        "render_cli_help (lem help)",
        &render_cli_help(),
        GOLDEN_CLI_HELP,
        "794b02a3be482d3276f987e82f03dade5e69eef9e4d96a2216ea3657e2ab9866",
    );
}

#[test]
fn render_json_and_cli_help_preserve_per_tool_fields() {
    let records: Vec<serde_json::Value> = serde_json::from_str(&render_json()).unwrap();
    let table = tools();
    assert_eq!(records.len(), table.len(), "all tools must render");
    for (r, t) in records.iter().zip(&table) {
        assert_eq!(r["name"], t.name);
        assert_eq!(r["description"], t.description);
        assert_eq!(r["input_schema"], t.input_schema);
        assert_eq!(r["output_schema"], t.output_schema, "output_schema dropped");
        assert_eq!(r["mutating"], t.mutating);
        assert_eq!(r["cost_class"], t.cost_class);
        assert_eq!(r["requires_role"], t.requires_role);
        assert_eq!(r["example"], t.example);
    }

    // CLI help renders each record's metadata: name, description, mutating, role, cost, example.
    let help = render_cli_help();
    let lines: Vec<&str> = help.lines().collect();
    for t in tools() {
        let idx = lines
            .iter()
            .position(|l| l.starts_with(&format!("{} — ", t.name)))
            .unwrap_or_else(|| panic!("tool {} missing from CLI help: {help}", t.name));
        let header = lines[idx];
        assert!(header.contains(&t.description), "description missing: {header}");
        assert!(header.contains(&format!("mutating={}", t.mutating)), "{header}");
        assert!(header.contains(&format!("role={}", t.requires_role)), "{header}");
        assert!(header.contains(&format!("cost={}", t.cost_class)), "{header}");
        let example_line = lines
            .get(idx + 1)
            .unwrap_or_else(|| panic!("example line missing for {}: {help}", t.name));
        assert!(
            example_line.contains(&format!("e.g. {}", t.example)),
            "example missing for {}: {example_line}",
            t.name
        );
    }
    // Human `lem help` is a compact one-line summary per tool; the full ToolRecord with
    // input_schema + output_schema renders on the machine doors, asserted in
    // `machine_door_renders_full_tool_record_schema_fields` below.
}

/// PLAN §12.5: the ToolRecord includes JSON Schema input and output schema, and the
/// machine-readable doors render that full record: `lem tools list --json` is
/// `render_json()`, `lem tools describe <name>` is `serde_json::to_value(record)`. The
/// compact human `lem help` line is a summary, so it is (correctly) not asserted here.
#[test]
fn machine_door_renders_full_tool_record_schema_fields() {
    // Unit side covers the machine rendering `render_json()` only. `lem tools describe`
    // parity against `lem tools list --json` is exercised through the real binary in
    // crates/lem/tests/cli.rs::tools_describe_matches_list_record_for_every_tool, so the
    // tautological `to_value(t) == t` self-comparison is deliberately not repeated here.
    let listed: serde_json::Value = serde_json::from_str(&render_json()).unwrap();
    let listed = listed.as_array().expect("tools list --json payload is an array");
    let table = tools();
    assert_eq!(listed.len(), table.len(), "tools list --json must render every tool");
    let expected_keys = [
        "name",
        "description",
        "input_schema",
        "output_schema",
        "mutating",
        "cost_class",
        "requires_role",
        "example",
    ];
    for (rec, t) in listed.iter().zip(&table) {
        let obj = rec.as_object().unwrap_or_else(|| panic!("tool record not an object: {rec}"));
        assert_eq!(obj.len(), expected_keys.len(), "tool {} has unexpected extra/missing fields", t.name);
        for k in expected_keys {
            assert!(obj.contains_key(k), "tools list --json for {} omits {k}", t.name);
        }
        assert_eq!(rec["name"], t.name);
        assert_eq!(
            rec["input_schema"], t.input_schema,
            "tools list --json for {} omits input_schema",
            t.name
        );
        assert_eq!(
            rec["output_schema"], t.output_schema,
            "tools list --json for {} omits output_schema",
            t.name
        );
    }
}

#[test]
fn mcp_surface_matches_record_table() {
    let mcp: serde_json::Value = serde_json::from_str(&render_mcp_tools_list()).unwrap();
    let records = tools();
    let names: Vec<&str> = mcp["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["engines.list", "config.get", "logs.search"]);
    for (m, r) in mcp["tools"].as_array().unwrap().iter().zip(&records) {
        // EVERY ToolRecord field rides along; input_schema -> inputSchema is the ONLY rename.
        assert_eq!(m["description"], r.description);
        assert_eq!(m["inputSchema"], r.input_schema);
        assert_eq!(m["output_schema"], r.output_schema, "output_schema dropped from MCP record");
        assert_eq!(m["mutating"], r.mutating, "mutating dropped from MCP record");
        assert_eq!(m["cost_class"], r.cost_class, "cost_class dropped from MCP record");
        assert_eq!(m["requires_role"], r.requires_role, "requires_role dropped from MCP record");
        assert_eq!(m["example"], r.example, "example dropped from MCP record");
        assert!(m.get("input_schema").is_none(), "MCP must re-key inputSchema: {m}");
    }
}

#[test]
fn call_unknown_tool_and_bad_args_are_error_records() {
    // no_such_bridge is covered separately below (it exposes a §12.5 production bug).
    let (_tmp, store, artifacts) = setup("call-err");

    let unknown = call("no.such.tool", &json!({}), &store, &artifacts);
    assert_eq!(unknown["ok"], json!(false));
    assert_eq!(unknown["error"]["code"], json!("unknown_tool"));
    assert!(unknown["error"]["message"].as_str().unwrap().contains("no.such.tool"));
    assert_eq!(unknown["error"]["hint"], json!("see `lem tools list --json`"));
    assert!(unknown.get("result").is_none());

    let bad_cfg = call("config.get", &json!({}), &store, &artifacts);
    assert_eq!(bad_cfg["ok"], json!(false));
    assert_eq!(bad_cfg["error"]["code"], json!("bad_args"));
    assert!(bad_cfg["error"]["message"].as_str().unwrap().contains("bridge is required"));

    let bad_logs_1 = call("logs.search", &json!({"bridge": "b"}), &store, &artifacts);
    assert_eq!(bad_logs_1["error"]["code"], json!("bad_args"));
    let bad_logs_2 = call(
        "logs.search",
        &json!({"query": "needle"}),
        &store,
        &artifacts,
    );
    assert_eq!(bad_logs_2["error"]["code"], json!("bad_args"));
    let bad_logs_3 = call("logs.search", &json!({}), &store, &artifacts);
    assert_eq!(bad_logs_3["error"]["code"], json!("bad_args"));

}

/// §12.5: errors are records `{"ok":false,"error":{code,message,hint}}` at the top level
/// (never `{"ok":true,"result":{"ok":false,"error":...}}`, which would make the CLI exit 0
/// and MCP report isError:false).
#[test]
fn config_get_no_such_bridge_is_a_top_level_error_record() {
    let (_tmp, store, artifacts) = setup("call-nosuch");
    let no_bridge = call("config.get", &json!({"bridge": "ghost"}), &store, &artifacts);
    assert_eq!(no_bridge["ok"], json!(false));
    assert_eq!(no_bridge["error"]["code"], json!("no_such_bridge"));
    assert!(no_bridge["error"]["message"].as_str().unwrap().contains("ghost"));
    assert!(!no_bridge["error"]["hint"].as_str().unwrap().is_empty());
}

/// §12.5 + PLAN-01 exit #3: searching a nonexistent bridge is a top-level
/// `no_such_bridge` error record (not ok:true []); an existing bridge with no runs is
/// legitimately `ok:true` with an empty result list.
#[test]
fn logs_search_ghost_bridge_is_error_record_and_existing_bridge_empty_is_ok() {
    let (_tmp, store, artifacts) = setup("search-ghost");

    let ghost = call(
        "logs.search",
        &json!({"bridge": "ghost", "query": "needle"}),
        &store,
        &artifacts,
    );
    assert_eq!(ghost["ok"], json!(false));
    assert_eq!(ghost["error"]["code"], json!("no_such_bridge"));
    assert!(ghost["error"]["message"].as_str().unwrap().contains("ghost"));
    assert!(!ghost["error"]["hint"].as_str().unwrap().is_empty());
    assert!(ghost.get("result").is_none());

    write_bridge(&store, "demo-b", "bridge = \"demo-b\"\n");
    let empty = call(
        "logs.search",
        &json!({"bridge": "demo-b", "query": "needle"}),
        &store,
        &artifacts,
    );
    assert_eq!(empty["ok"], json!(true));
    assert_eq!(empty["result"], json!([]));
}

#[test]
fn engines_list_returns_config_rev_and_last_index_entry() {
    let (_tmp, store, artifacts) = setup("engines");
    let toml = "bridge = \"demo-b\"\n\n[definition]\nname = \"d\"\n";
    write_bridge(&store, "demo-b", toml);
    let rev = store.revision_of("bridges/demo-b/desired.toml").unwrap();

    let open = json!({"kind": "open", "run_id": "r1"});
    let close = json!({"kind": "close", "run_id": "r1", "artifact_sha256": "abc"});
    store.append_index("demo-b", &open).unwrap();
    store.append_index("demo-b", &close).unwrap();

    let out = call("engines.list", &json!({}), &store, &artifacts);
    assert_eq!(out["ok"], json!(true));
    let arr = out["result"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    let e = arr[0].as_object().unwrap();
    assert_eq!(e.keys().count(), 3, "engines.list shape: bridge, config_rev, last_index_entry");
    assert_eq!(arr[0]["bridge"], json!("demo-b"));
    assert_eq!(arr[0]["config_rev"], json!(rev));
    assert_eq!(arr[0]["last_index_entry"], close, "last entry must be the latest index line");
}

#[test]
fn logs_search_limit_run_filter_and_artifact_missing_never_silent() {
    let (_tmp, store, artifacts) = setup("search");
    write_bridge(&store, "demo-b", "bridge = \"demo-b\"\n");

    // run r1: 5 matching lines, run r2: 2 matching lines
    let artifact1 = b"{\"raw\":\"needle r1-a\",\"seq\":1}\n{\"raw\":\"needle r1-b\",\"seq\":2}\n{\"raw\":\"needle r1-c\",\"seq\":3}\n{\"raw\":\"needle r1-d\",\"seq\":4}\n{\"raw\":\"needle r1-e\",\"seq\":5}\n";
    let sha1 = put_artifact(&artifacts, artifact1).unwrap();
    let artifact2 = b"{\"raw\":\"needle r2-a\",\"seq\":1}\n{\"raw\":\"needle r2-b\",\"seq\":2}\n";
    let sha2 = put_artifact(&artifacts, artifact2).unwrap();
    store
        .append_index(
            "demo-b",
            &json!({"kind": "close", "run_id": "r1", "artifact_sha256": sha1}),
        )
        .unwrap();
    store
        .append_index(
            "demo-b",
            &json!({"kind": "close", "run_id": "r2", "artifact_sha256": sha2}),
        )
        .unwrap();

    // limit cap: at most `limit` hits, in artifact order
    let capped = call(
        "logs.search",
        &json!({"bridge": "demo-b", "query": "needle", "limit": 2}),
        &store,
        &artifacts,
    );
    assert_eq!(capped["ok"], json!(true));
    let hits = capped["result"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "limit cap ignored");
    assert_eq!(hits[0]["raw"], json!("needle r1-a"));
    assert_eq!(hits[1]["raw"], json!("needle r1-b"));
    assert!(hits.iter().all(|h| h["run_id_search"] == json!("r1")));
    assert!(hits.iter().all(|h| h["seq"].is_u64()));

    // run filter: restrict to r2
    let filtered = call(
        "logs.search",
        &json!({"bridge": "demo-b", "query": "needle", "run": "r2"}),
        &store,
        &artifacts,
    );
    let fhits = filtered["result"].as_array().unwrap();
    assert_eq!(fhits.len(), 2);
    assert_eq!(fhits[0]["raw"], json!("needle r2-a"));
    assert_eq!(fhits[1]["raw"], json!("needle r2-b"));
    assert!(fhits.iter().all(|h| h["run_id_search"] == json!("r2")));

    // artifact_missing (§5.3 never-silent): commit a close record, then DELETE the artifact.
    let artifact3 = b"{\"raw\":\"needle r3-a\",\"seq\":1}\n";
    let sha3 = put_artifact(&artifacts, artifact3).unwrap();
    let p3 = artifact_path(&artifacts, &sha3);
    assert!(p3.exists());
    store
        .append_index(
            "demo-b",
            &json!({"kind": "close", "run_id": "r3", "artifact_sha256": sha3}),
        )
        .unwrap();
    std::fs::remove_file(&p3).unwrap();
    assert!(!p3.exists());

    let missing = call(
        "logs.search",
        &json!({"bridge": "demo-b", "query": "needle", "run": "r3"}),
        &store,
        &artifacts,
    );
    assert_eq!(missing["ok"], json!(true));
    let mhits = missing["result"].as_array().unwrap();
    assert_eq!(mhits.len(), 1, "missing artifact must stay visible, not silently empty");
    assert_eq!(mhits[0]["run_id"], json!("r3"));
    assert_eq!(mhits[0]["artifact_missing"], json!(true));
}
