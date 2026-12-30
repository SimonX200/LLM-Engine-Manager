mod mcp;
mod cli;

use cli::bridge::{c_bridge_new, c_bridge_push, c_bridge_run, c_bridge_set};
use cli::commit::{c_definition_commit, c_extract_append};
use cli::render::{c_tools_describe, c_tools_render, c_tools_run};
use cli::store::{c_store_init, c_store_log};
use lem_store::{Store, UsageError};
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;

pub(crate) type R<T> = Result<T, Box<dyn std::error::Error>>;

/// §12.5 process exit codes — ONE mapping from an error code to an exit status. The table covers
/// the registry's recorded error codes plus CLI usage/internal failures.
fn exit_code_for(code: &str) -> i32 {
    match code {
        // §12.5: usage errors and tool argument errors → 2
        "usage" | "bad_args" | "unknown_tool" => 2,
        // §12.5: precondition failed (e.g. ghost bridge) → 3
        "no_such_bridge" => 3,
        // §4.4 validate-before-apply rejection (bad template/desired/policy): the bundle was
        // refused before anything hit disk — an input/data error, not a precondition (§12.5 → 2).
        "bundle_invalid" => 2,
        // documented internal: search_failed has no §12.5 code that fits (not usage, not a
        // precondition, not budget/lease, transport or engine-side failure)
        "search_failed" | "internal" => 1,
        _ => 1,
    }
}

/// Typed CLI failure (§12.5): carries the error code (its exit status comes from the single
/// `exit_code_for` table) and whether the human stderr line was already emitted.
#[derive(Debug)]
pub(crate) struct CliFail {
    msg: String,
    code: String,
    reported: bool,
}
impl CliFail {
    pub(crate) fn new(code: &str, msg: impl Into<String>) -> Self {
        CliFail {
            msg: msg.into(),
            code: code.to_string(),
            reported: false,
        }
    }
    fn already_reported(code: &str) -> Self {
        CliFail {
            msg: String::new(),
            code: code.to_string(),
            reported: true,
        }
    }
    fn exit_code(&self) -> i32 {
        exit_code_for(&self.code)
    }
}
impl fmt::Display for CliFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}
impl std::error::Error for CliFail {}

/// The ONE output path for the whole binary (§12.5): writes `s` to `w` via `io::Write` and
/// flushes. A closed reader (`lem tools list | head -n 0`) is end-of-stream, not a failure —
/// `BrokenPipe` maps to success, so the process exits 0 instead of panicking.
pub(crate) fn emit(w: &mut impl Write, s: &str) -> R<()> {
    match w.write_all(s.as_bytes()).and_then(|()| w.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let code = match dispatch(&a) {
        Ok(()) => 0,
        Err(e) => {
            // ONE stderr line (or none if already reported, e.g. `lem help` printed usage text):
            // the JSON error record itself is emitted only by c_emit onto stdout, exactly once.
            let (exit, human_line) = match (e.downcast_ref::<CliFail>(), e.downcast_ref::<UsageError>()) {
                (Some(f), _) => (
                    f.exit_code(),
                    (!f.reported).then(|| format!("lem: {}\n", f.msg)),
                ),
                // commit-metadata rejection from lem-store: a usage error (§12.5 exit 2)
                (_, Some(u)) => (exit_code_for("usage"), Some(format!("lem: {u}\n"))),
                (None, None) => (exit_code_for("internal"), Some(format!("lem: {e}\n"))),
            };
            if let Some(line) = human_line {
                // stderr is best-effort too: a closed pipe there must not mask the real error.
                let _ = emit(&mut std::io::stderr().lock(), &line);
            }
            exit
        }
    };
    std::process::exit(code);
}

// ---------------------------------------------------------------- tiny argv helpers (spike)

pub(crate) fn opt(all: &[String], name: &str) -> Option<String> {
    all.iter()
        .position(|x| x == name)
        .and_then(|i| all.get(i + 1))
        .cloned()
}
pub(crate) fn opts(all: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, x) in all.iter().enumerate() {
        if x == name {
            if let Some(v) = all.get(i + 1) {
                if !v.starts_with("--") {
                    out.push(v.clone());
                }
            }
        }
    }
    out
}
pub(crate) fn pos(all: &[String], after: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = after;
    while i < all.len() {
        if all[i].starts_with("--") {
            i += 2;
        } else {
            out.push(all[i].clone());
            i += 1;
        }
    }
    out
}
pub(crate) fn store_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--store").unwrap_or_else(|| "store".into()))
}
pub(crate) fn artifacts_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--artifacts").unwrap_or_else(|| "artifacts".into()))
}
pub(crate) fn state_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--state").unwrap_or_else(|| "bridge-state".into()))
}
pub(crate) fn actor(a: &[String]) -> String {
    opt(a, "--actor").unwrap_or_else(|| "cli:operator".into())
}
pub(crate) fn reason(a: &[String]) -> String {
    opt(a, "--reason").unwrap_or_else(|| "edit".into())
}
pub(crate) fn open_store(a: &[String]) -> R<Store> {
    Store::open(&store_path(a))
}

/// User-editable config files are read BOM-stripped (AGENTS.md rule: strip a UTF-8 BOM when
/// READING such files; `lem_proto::strip_utf8_bom` is the single-source helper). Every store
/// read that feeds a TOML parse or a bundle payload goes through here; raw-byte reads
/// (revision hashes, the committed extract.toml bytes on `definition commit --from`) do not —
/// git carries the user's bytes, readers strip.
pub(crate) fn read_user_str(store: &Store, rel: &str) -> R<String> {
    Ok(lem_proto::strip_utf8_bom(&store.read_str(rel)?).to_string())
}

fn dispatch(a: &[String]) -> R<()> {
    let cmd = a.first().map(|s| s.as_str()).unwrap_or("");
    let sub = a.get(1).map(|s| s.as_str()).unwrap_or("");
    match (cmd, sub) {
        ("store", "init") => c_store_init(a),
        ("store", "log") => c_store_log(a),
        ("definition", "commit") => c_definition_commit(a),
        ("extract", "append") => c_extract_append(a),
        ("bridge", "new") => c_bridge_new(a),
        ("bridge", "set") => c_bridge_set(a),
        ("bridge", "push") => c_bridge_push(a),
        ("bridge", "run") => c_bridge_run(a),
        ("tools", "list") => {
            emit(&mut std::io::stdout().lock(), &lem_registry::render_json())?;
            Ok(())
        }
        ("tools", "describe") => c_tools_describe(a),
        ("tools", "run") => c_tools_run(a),
        ("tools", "render") => c_tools_render(a),
        ("engines", "list") => c_call(a, "engines.list", &serde_json::json!({})),
        ("config", "get") => {
            let b = opt(a, "--bridge").ok_or_else(|| CliFail::new("usage", "usage: --bridge"))?;
            c_call(a, "config.get", &serde_json::json!({"bridge": b}))
        }
        ("logs", "search") => {
            let mut q = serde_json::Map::new();
            for (k, f) in [("bridge", "--bridge"), ("query", "--query"), ("run", "--run")] {
                if let Some(v) = opt(a, f) {
                    q.insert(k.into(), v.into());
                }
            }
            if let Some(l) = opt(a, "--limit").and_then(|v| v.parse::<u64>().ok()) {
                q.insert("limit".into(), l.into());
            }
            c_call(a, "logs.search", &serde_json::Value::Object(q))
        }
        ("mcp", _) => mcp::serve(&store_path(a), &artifacts_path(a)),
        ("help", _) | ("", _) => {
            let _ = emit(
                &mut std::io::stderr().lock(),
                &format!(
                    "usage: lem <store|definition|extract|bridge|tools|engines|config|logs|mcp> …\n{}",
                    lem_registry::render_cli_help()
                ),
            );
            // usage text already printed: exit 2 without a trailing `lem: usage` duplicate
            Err(CliFail::already_reported("usage").into())
        }
        _ => Err(CliFail::new("usage", format!("usage: unknown command {cmd}")).into()),
    }
}

pub(crate) fn print_ok(v: &serde_json::Value) -> R<()> {
    let mut s = serde_json::to_string_pretty(v).unwrap();
    s.push('\n');
    emit(&mut std::io::stdout().lock(), &s)
}


fn c_call(a: &[String], tool: &str, args: &serde_json::Value) -> R<()> {
    let store = open_store(a)?;
    c_emit(lem_registry::call(tool, args, &store, &artifacts_path(a)))
}

pub(crate) fn c_emit(out: serde_json::Value) -> R<()> {
    if out.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        print_ok(&out["result"])?;
        Ok(())
    } else {
        // §12.5: errors are records, not prose — the top-level error record goes to stdout
        // ONLY, exactly once. main derives the exit status from the one code→exit table and
        // prints at most one human stderr line (never a duplicate `lem: x` + `lem: usage`).
        print_ok(&out)?;
        let code = out["error"]["code"].as_str().unwrap_or("internal");
        let msg = out["error"]["message"].as_str().unwrap_or("");
        Err(CliFail::new(code, format!("{code}: {msg}")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::exit_code_for;
    use lem_proto::validate_bridge_name;

    #[test]
    fn bridge_name_accepts_spec_slug_shapes() {
        assert!(validate_bridge_name("ab").is_ok(), "min length 2 must be accepted (§4.5)");
        assert!(validate_bridge_name("a.b_c-d").is_ok(), "dot underscore dash allowed after first char");
        let len63 = format!("a{}", "b".repeat(62));
        assert_eq!(len63.len(), 63);
        assert!(validate_bridge_name(&len63).is_ok(), "len 63 max must be accepted");
    }

    #[test]
    fn bridge_name_rejects_bad_lengths_reserved_and_shape_violations() {
        assert!(validate_bridge_name("a").is_err(), "len 1 must be rejected (min 2)");
        let len64 = format!("a{}", "b".repeat(63));
        assert_eq!(len64.len(), 64);
        assert!(validate_bridge_name(&len64).is_err(), "len 64 must be rejected (max 63)");
        assert!(validate_bridge_name("-ab").is_err(), "leading - must be rejected");
        assert!(validate_bridge_name("Ab").is_err(), "uppercase must be rejected");
        assert!(validate_bridge_name("AB").is_err(), "uppercase must be rejected");
        for reserved in ["tune", "list", "new"] {
            assert!(
                validate_bridge_name(reserved).is_err(),
                "reserved word {reserved} (§4.5) must be rejected"
            );
        }
    }

    #[test]
    fn exit_code_table_matches_12_5_codes() {
        assert_eq!(exit_code_for("usage"), 2);
        assert_eq!(exit_code_for("bad_args"), 2);
        assert_eq!(exit_code_for("unknown_tool"), 2);
        assert_eq!(exit_code_for("no_such_bridge"), 3);
        assert_eq!(exit_code_for("search_failed"), 1);
        assert_eq!(exit_code_for("internal"), 1);
        // round-2 W9: bundle_invalid is a DATA error class → 2 (not precondition 3)
        assert_eq!(exit_code_for("bundle_invalid"), 2);
    }
}