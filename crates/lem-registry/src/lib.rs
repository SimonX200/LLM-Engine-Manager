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
            example: "lem config get --bridge demo-a --json".into(),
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
            example: "lem logs search --bridge demo-a --query 'loaded in' --json".into(),
        },
    ]
}

/// Canonical bytes for tools.json / `tools list --json` — one fn, both doors, no drift.
pub fn render_json() -> String {
    let mut s = serde_json::to_string_pretty(&tools()).unwrap();
    s.push('\n');
    s
}

/// The MCP `tools/list` result — the SAME full ToolRecord per tool with ONLY the MCP-mandated
/// `input_schema` → `inputSchema` key rename; every other field (`output_schema`, `mutating`,
/// `cost_class`, `requires_role`, `example`) keeps its serde field name and rides along.
/// `render_json()` (tools.json / CLI) is the other rendering of the same table; tests assert
/// payload parity so no door can drop part of the record.
pub fn render_mcp_tools_list() -> String {
    let arr: Vec<serde_json::Value> = tools()
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
                "output_schema": t.output_schema,
                "mutating": t.mutating,
                "cost_class": t.cost_class,
                "requires_role": t.requires_role,
                "example": t.example,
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

/// A tool arm's typed outcome (§12.5): `Data` is wrapped centrally into `{ok:true,result}`,
/// `Error` is a complete error record that passes through as-is. No shape-sniffing of values.
pub enum ToolOutcome {
    Data(serde_json::Value),
    Error(serde_json::Value),
}

fn err_record(code: &str, msg: String, hint: &str) -> serde_json::Value {
    serde_json::json!({"ok": false, "error": {"code": code, "message": msg, "hint": hint}})
}

fn invoke(name: &str, args: &serde_json::Value, store: &Store, artifacts: &Path) -> ToolOutcome {
    if !tools().iter().any(|t| t.name == name) {
        return ToolOutcome::Error(err_record(
            "unknown_tool",
            format!("no tool named {name}"),
            "see `lem tools list --json`",
        ));
    }
    let req = |k: &str| args.get(k).and_then(|v| v.as_str()).map(String::from);
    match name {
        "engines.list" => {
            let mut v = Vec::new();
            for b in store.bridges() {
                let rel = format!("bridges/{b}/desired.toml");
                let rev = store.revision_of(&rel).unwrap_or_default();
                let idx = store.read_index(&b).unwrap_or_default();
                let last_run = idx.last().cloned().unwrap_or(serde_json::Value::Null);
                v.push(serde_json::json!({"bridge": b, "config_rev": rev, "last_index_entry": last_run}));
            }
            ToolOutcome::Data(serde_json::Value::Array(v))
        }
        "config.get" => {
            let Some(b) = req("bridge") else {
                return ToolOutcome::Error(err_record(
                    "bad_args",
                    "bridge is required".into(),
                    "config.get {\"bridge\":\"<name>\"}",
                ));
            };
            let rel = format!("bridges/{b}/desired.toml");
            // BOM-stripped on read (AGENTS.md user-editable-config rule; single-source helper
            // in lem_proto) — the door never hands a BOM back to CLI/MCP callers.
            match (store.read_str(&rel), store.revision_of(&rel)) {
                (Ok(desired_src), Ok(rev)) => ToolOutcome::Data(
                    serde_json::json!({"bridge": b, "revision": rev, "desired_toml": lem_proto::strip_utf8_bom(&desired_src)}),
                ),
                _ => ToolOutcome::Error(err_record(
                    "no_such_bridge",
                    format!("no config for bridge {b}"),
                    "create it or check the name (engines.list)",
                )),
            }
        }
        "logs.search" => {
            let (Some(b), Some(q)) = (req("bridge"), req("query")) else {
                return ToolOutcome::Error(err_record(
                    "bad_args",
                    "bridge and query are required".into(),
                    "logs.search {\"bridge\":\"..\",\"query\":\"..\"}",
                ));
            };
            let rel = format!("bridges/{b}/desired.toml");
            if !store.exists(&rel) {
                return ToolOutcome::Error(err_record(
                    "no_such_bridge",
                    format!("no config for bridge {b}"),
                    "create it or check the name (engines.list)",
                ));
            }
            let run_filter = req("run");
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            match search(store, artifacts, &b, &q, run_filter.as_deref(), limit) {
                Ok(hits) => ToolOutcome::Data(serde_json::Value::Array(hits)),
                Err(e) => ToolOutcome::Error(err_record(
                    "search_failed",
                    e.to_string(),
                    "is the bridge name right? was a run recorded?",
                )),
            }
        }
        // Defensive: the tools() pre-check above should catch unknown names, but if the table
        // and dispatch ever drift, return the same error record instead of panicking.
        other => ToolOutcome::Error(err_record(
            "unknown_tool",
            format!("no tool named {other}"),
            "see `lem tools list --json`",
        )),
    }
}

/// The single call path. Errors are records, not prose (§12.5); the arm's typed outcome is
/// wrapped centrally: `Data` → `{ok:true,result}`, `Error` → the record as-is.
pub fn call(
    name: &str,
    args: &serde_json::Value,
    store: &Store,
    artifacts: &Path,
) -> serde_json::Value {
    match invoke(name, args, store, artifacts) {
        ToolOutcome::Data(v) => serde_json::json!({"ok": true, "result": v}),
        ToolOutcome::Error(record) => record,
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
