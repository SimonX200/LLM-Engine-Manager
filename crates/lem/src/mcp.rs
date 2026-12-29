//! `lem mcp` — stdio JSON-RPC (newline-delimited) exposing the SAME registry the CLI renders
//! (§15: stdio reaches the core in-process; §18: this is why the two doors cannot drift).
use lem_store::Store;
use std::io::{BufRead, Write};
use std::path::Path;

pub fn serve(store_path: &Path, artifacts: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open(store_path)?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue; // not JSON-RPC — ignore (spike)
        };
        let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue; // notification — no response
        };
        let resp = match method {
            "initialize" => ok(
                &id,
                serde_json::json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "lem", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            "tools/list" => match serde_json::from_str(&lem_registry::render_mcp_tools_list()) {
                Ok(result) => ok(&id, result),
                Err(e) => err(&id, -32603, &e.to_string()),
            },
            "tools/call" => {
                let p = msg.get("params").cloned().unwrap_or(serde_json::json!({}));
                let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = p.get("arguments").cloned().unwrap_or(serde_json::json!({}));
                let out = lem_registry::call(name, &args, &store, artifacts);
                let is_err = out.get("ok").and_then(|v| v.as_bool()) != Some(true);
                let payload = if is_err { &out["error"] } else { &out["result"] };
                let text = serde_json::to_string(payload).unwrap_or_default();
                ok(
                    &id,
                    serde_json::json!({"content": [{"type": "text", "text": text}], "isError": is_err}),
                )
            }
            other => err(&id, -32601, &format!("method not found: {other}")),
        };
        // A closed reader is end-of-stream, not an error (§15): BrokenPipe → break →
        // Ok(()) → exit 0, never a "lem: Broken pipe" panic.
        let mut out = stdout.lock();
        match out
            .write_all(resp.as_bytes())
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| out.flush())
        {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn ok(id: &serde_json::Value, result: serde_json::Value) -> String {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}
fn err(id: &serde_json::Value, code: i32, msg: &str) -> String {
    serde_json::json!({"jsonrpc": "2.0", "id": id,
        "error": {"code": code, "message": msg}})
        .to_string()
}
