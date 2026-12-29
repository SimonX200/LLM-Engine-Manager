//! lem-registry — the one table of tool records (§12.5). CLI help, `interface/tools.json`, and
//! MCP `tools/list` are all rendered from `tools()`, and `call()` is the single dispatch both
//! doors use — so "the two descriptions differ" and "works over MCP, broken from the CLI" are
//! structurally impossible in M0 (§18).
use lem_proto::ToolRecord;
use lem_store::{artifact_path, Store};
use std::path::Path;

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

fn schema(props: serde_json::Value, required: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

/// The truth. Order fixed, schemas built from json! (Map is sorted) — byte-stable.
pub fn tools() -> Vec<ToolRecord> {
    vec![
        ToolRecord {
            name: "engines.list".into(),
            description: "List all bridge instances (name · definition · model, §4.5) with their latest recorded state."
                .into(),
            input_schema: schema(serde_json::json!({}), &[]),
            output_schema: serde_json::json!({"type": "array", "items": {"type": "object"}}),
            mutating: false,
            cost_class: "free".into(),
            requires_role: "observer".into(),
            example: "lem engines list --json".into(),
        },
        ToolRecord {
            name: "config.get".into(),
            description: "Read a bridge's desired config (raw TOML) plus its content-addressed revision id (§5)."
                .into(),
            input_schema: schema(
                serde_json::json!({"bridge": {"type": "string", "description": "the bridge name (§4.5)"}}),
                &["bridge"],
            ),
            output_schema: serde_json::json!({"type": "object"}),
            mutating: false,
            cost_class: "free".into(),
            requires_role: "observer".into(),
            example: "lem config get --bridge qwen4-eval-a --json".into(),
        },
        ToolRecord {
            name: "logs.search".into(),
            description: "Substring search over a bridge's run artifacts (timestamped JSONL, §6). Returns matching records with run_id, seq and provenance fields; capped by limit."
                .into(),
            input_schema: schema(
                serde_json::json!({
                    "bridge": {"type": "string"},
                    "query": {"type": "string"},
                    "run": {"type": "string", "description": "optional: restrict to one run_id"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 1000}
                }),
                &["bridge", "query"],
            ),
            output_schema: serde_json::json!({"type": "array", "items": {"type": "object"}}),
            mutating: false,
            cost_class: "cheap".into(),
            requires_role: "observer".into(),
            example: "lem logs search --bridge qwen4-eval-a --query 'loaded in' --json".into(),
        },
    ]
}

/// Canonical bytes for tools.json / `tools list --json` — one fn, both doors, no drift.
pub fn render_json() -> String {
    let mut s = serde_json::to_string_pretty(&tools()).unwrap();
    s.push('\n');
    s
}

/// The MCP `tools/list` result — the SAME record array, re-keyed only where MCP demands
/// (`inputSchema`). Identity of payload content is asserted in tests.
pub fn render_mcp_tools_list() -> String {
    let arr: Vec<serde_json::Value> = tools()
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })
        })
        .collect();
    let mut s = serde_json::to_string_pretty(&serde_json::json!({"tools": arr})).unwrap();
    s.push('\n');
    s
}

pub fn render_cli_help() -> String {
    let mut s = String::new();
    for t in tools() {
        s.push_str(&format!(
            "{} — {} [mutating={} role={} cost={}]\n  e.g. {}\n",
            t.name, t.description, t.mutating, t.requires_role, t.cost_class, t.example
        ));
    }
    s
}

/// The single call path. Errors are records, not prose (§12.5).
pub fn call(
    name: &str,
    args: &serde_json::Value,
    store: &Store,
    artifacts: &Path,
) -> serde_json::Value {
    let err = |code: &str, msg: String, hint: &str| {
        serde_json::json!({"ok": false, "error": {"code": code, "message": msg, "hint": hint}})
    };
    if !tools().iter().any(|t| t.name == name) {
        return err(
            "unknown_tool",
            format!("no tool named {name}"),
            "see `lem tools list --json`",
        );
    }
    let req = |k: &str| args.get(k).and_then(|v| v.as_str()).map(String::from);
    let out: R<serde_json::Value> = match name {
        "engines.list" => {
            let mut v = Vec::new();
            for b in store.bridges() {
                let rel = format!("bridges/{b}/desired.toml");
                let rev = store.revision_of(&rel).unwrap_or_default();
                let idx = store.read_index(&b).unwrap_or_default();
                let last_run = idx.last().cloned().unwrap_or(serde_json::Value::Null);
                v.push(serde_json::json!({"bridge": b, "config_rev": rev, "last_index_entry": last_run}));
            }
            Ok(serde_json::Value::Array(v))
        }
        "config.get" => {
            let Some(b) = req("bridge") else {
                return err("bad_args", "bridge is required".into(), "config.get {\"bridge\":\"<name>\"}");
            };
            let rel = format!("bridges/{b}/desired.toml");
            match (store.read_str(&rel), store.revision_of(&rel)) {
                (Ok(toml), Ok(rev)) => Ok(serde_json::json!({"bridge": b, "revision": rev, "desired_toml": toml})),
                _ => Ok(err("no_such_bridge", format!("no config for bridge {b}"), "create it or check the name (engines.list)")),
            }
        }
        "logs.search" => {
            let (Some(b), Some(q)) = (req("bridge"), req("query")) else {
                return err("bad_args", "bridge and query are required".into(), "logs.search {\"bridge\":\"..\",\"query\":\"..\"}");
            };
            let run_filter = req("run");
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            match search(store, artifacts, &b, &q, run_filter.as_deref(), limit) {
                Ok(hits) => Ok(serde_json::Value::Array(hits)),
                Err(e) => Ok(err("search_failed", e.to_string(), "is the bridge name right? was a run recorded?")),
            }
        }
        other => unreachable!("{other}"),
    };
    match out {
        Ok(v) => serde_json::json!({"ok": true, "result": v}),
        Err(e) => err("internal", e.to_string(), "check store/artifacts paths"),
    }
}

fn search(
    store: &Store,
    artifacts: &Path,
    bridge: &str,
    query: &str,
    run_filter: Option<&str>,
    limit: usize,
) -> R<Vec<serde_json::Value>> {
    let mut hits = Vec::new();
    for entry in store.read_index(bridge)? {
        if entry["kind"] != "close" {
            continue;
        }
        let run_id = entry["run_id"].as_str().unwrap_or_default().to_string();
        if let Some(rf) = run_filter {
            if rf != run_id {
                continue;
            }
        }
        let Some(sha) = entry["artifact_sha256"].as_str() else {
            continue;
        };
        let p = artifact_path(artifacts, sha);
        if !p.exists() {
            hits.push(serde_json::json!({"run_id": run_id, "artifact_missing": true})); // §5.3: never silently empty
            continue;
        }
        for line in String::from_utf8_lossy(&std::fs::read(p)?).lines() {
            if line.contains(query) {
                let mut rec: serde_json::Value =
                    serde_json::from_str(line).unwrap_or_else(|_| serde_json::json!({"raw": line}));
                rec["run_id_search"] = serde_json::json!(run_id);
                hits.push(rec);
                if hits.len() >= limit {
                    return Ok(hits);
                }
            }
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tools_table_is_byte_stable() {
        assert_eq!(render_json(), render_json());
        assert_eq!(render_mcp_tools_list(), render_mcp_tools_list());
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
            assert_eq!(m["description"], r.description);
            assert_eq!(m["inputSchema"], r.input_schema);
        }
    }
}
