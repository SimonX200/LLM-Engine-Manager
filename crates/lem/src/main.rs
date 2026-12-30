mod mcp;

use lem_bridge::render::render_launch;
use lem_bridge::{run_bridge, BridgePaths};
use lem_proto::{
    now_utc, validate_bridge_name, ApplyPolicy, Bundle, LaunchTemplate, ModelRef, Policy,
    RestartBackoff, RunClose, RunOpen,
};
use lem_store::{put_artifact, validate_commit_meta, validate_definition_name, Store, UsageError};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;

type R<T> = Result<T, Box<dyn std::error::Error>>;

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
struct CliFail {
    msg: String,
    code: String,
    reported: bool,
}
impl CliFail {
    fn new(code: &str, msg: impl Into<String>) -> Self {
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
fn emit(w: &mut impl Write, s: &str) -> R<()> {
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

fn opt(all: &[String], name: &str) -> Option<String> {
    all.iter()
        .position(|x| x == name)
        .and_then(|i| all.get(i + 1))
        .cloned()
}
fn opts(all: &[String], name: &str) -> Vec<String> {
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
fn pos(all: &[String], after: usize) -> Vec<String> {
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
fn store_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--store").unwrap_or_else(|| "store".into()))
}
fn artifacts_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--artifacts").unwrap_or_else(|| "artifacts".into()))
}
fn state_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--state").unwrap_or_else(|| "bridge-state".into()))
}
fn actor(a: &[String]) -> String {
    opt(a, "--actor").unwrap_or_else(|| "cli:operator".into())
}
fn reason(a: &[String]) -> String {
    opt(a, "--reason").unwrap_or_else(|| "edit".into())
}
fn open_store(a: &[String]) -> R<Store> {
    Store::open(&store_path(a))
}

/// User-editable config files are read BOM-stripped (AGENTS.md rule: strip a UTF-8 BOM when
/// READING such files; `lem_proto::strip_utf8_bom` is the single-source helper). Every store
/// read that feeds a TOML parse or a bundle payload goes through here; raw-byte reads
/// (revision hashes, the committed extract.toml bytes on `definition commit --from`) do not —
/// git carries the user's bytes, readers strip.
fn read_user_str(store: &Store, rel: &str) -> R<String> {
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

fn print_ok(v: &serde_json::Value) -> R<()> {
    let mut s = serde_json::to_string_pretty(v).unwrap();
    s.push('\n');
    emit(&mut std::io::stdout().lock(), &s)
}

// ---------------------------------------------------------------- store + definitions

fn c_store_init(a: &[String]) -> R<()> {
    let p = store_path(a);
    if p.join(".git").exists() {
        emit(
            &mut std::io::stdout().lock(),
            &format!("store already initialized: {}\n", p.display()),
        )?;
        return Ok(());
    }
    Store::init(&p)?;
    emit(
        &mut std::io::stdout().lock(),
        &format!("initialized git store at {}\n", p.display()),
    )?;
    Ok(())
}

fn c_store_log(a: &[String]) -> R<()> {
    let n = opt(a, "--n").and_then(|v| v.parse().ok()).unwrap_or(20usize);
    emit(
        &mut std::io::stdout().lock(),
        &format!("{}\n", open_store(a)?.log(n)?),
    )?;
    Ok(())
}

fn c_definition_commit(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let from = PathBuf::from(
        opt(a, "--from").ok_or_else(|| CliFail::new("usage", "usage: --from <dir>"))?,
    );
    let def_src_raw = std::fs::read_to_string(from.join("definition.toml"))?;
    // BOM-stripped for the parse (user-editable config rule); the committed definition.toml is
    // re-serialized below anyway. extract.toml bytes are written RAW (git carries the user's
    // bytes; readers strip on read).
    let def_src = lem_proto::strip_utf8_bom(&def_src_raw);
    let ext_src = std::fs::read_to_string(from.join("extract.toml"))?;
    let v: toml::Value = def_src.parse()?;
    let name = v
        .get("id")
        .and_then(|i| i.get("name"))
        .and_then(|n| n.as_str())
        .ok_or("definition.toml needs [id].name")?
        .to_string();
    // Atomic rejection: validate name + metadata BEFORE any definitions/<name>/ write or bump.
    validate_definition_name(&name)?;
    let actor = actor(a);
    let reason = reason(a);
    let msg = format!("definition: {name} updated");
    validate_commit_meta(&msg, &actor, &reason)?;
    let def_rel = format!("definitions/{name}/definition.toml");
    let ext_rel = format!("definitions/{name}/extract.toml");
    let mut v = v;
    if store.exists(&def_rel) {
        // every accepted edit bumps the revision (§4.3)
        let old_src = read_user_str(&store, &def_rel)?;
        let old: toml::Value = old_src.parse()?;
        if let Some(toml::Value::Integer(cur)) = old.get("id").and_then(|i| i.get("version")) {
            if let Some(toml::Value::Table(t)) = v.get_mut("id") {
                t.insert("version".into(), toml::Value::Integer(cur + 1));
            }
        }
    }
    store.write_uncommitted(&def_rel, toml::to_string_pretty(&v)?.as_bytes())?;
    store.write_uncommitted(&ext_rel, ext_src.as_bytes())?;
    let commit = store.commit_files(
        &[def_rel.as_str(), ext_rel.as_str()],
        &msg,
        &actor,
        &reason,
    )?;
    print_ok(&serde_json::json!({"definition": name, "commit": commit}))?;
    Ok(())
}

fn c_extract_append(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let name = opt(a, "--name")
        .ok_or_else(|| CliFail::new("usage", "usage: --name"))?;
    let block = opt(a, "--block")
        .ok_or_else(|| CliFail::new("usage", "usage: --block '<toml>'"))?;
    // Atomic rejection: validate the definition name + metadata BEFORE any write.
    validate_definition_name(&name)?;
    let actor = actor(a);
    let reason = reason(a);
    let msg = format!("extract: append rule to {name}");
    validate_commit_meta(&msg, &actor, &reason)?;
    let rel = format!("definitions/{name}/extract.toml");
    if !store.exists(&rel) {
        return Err(format!("no extract.toml for {name} (commit the definition first)").into());
    }
    let cur_src = read_user_str(&store, &rel)?;
    let mut cur = cur_src;
    cur.push_str("\n");
    cur.push_str(&block);
    cur.push('\n');
    store.write_uncommitted(&rel, cur.as_bytes())?;
    // the definition revision bumps with its extraction rules too (§5.2)
    let drel = format!("definitions/{name}/definition.toml");
    if let Ok(mut dv) = read_user_str(&store, &drel) {
        if let Ok(mut v) = dv.parse::<toml::Value>() {
            if let Some(toml::Value::Table(t)) = v.get_mut("id") {
                let cur_v = t
                    .get("version")
                    .and_then(|x| x.as_integer())
                    .unwrap_or(0);
                t.insert("version".into(), toml::Value::Integer(cur_v + 1));
                dv = toml::to_string_pretty(&v)?;
                store.write_uncommitted(&drel, dv.as_bytes())?;
            }
        }
    }
    let commit = store.commit_files(
        &[rel.as_str(), drel.as_str()],
        &msg,
        &actor,
        &reason,
    )?;
    print_ok(&serde_json::json!({"definition": name, "commit": commit, "extract_sha256_16": store.staged_revision_of(&rel)?}))?;
    Ok(())
}

// ---------------------------------------------------------------- bridges

fn c_bridge_new(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let bridge = opt(a, "--bridge")
        .ok_or_else(|| CliFail::new("usage", "usage: --bridge <name>"))?;
    // §4.5 slug + reserved validation is single-sourced in lem-proto (shared with the bridge's
    // validate.rs); the CLI keeps its exact pinned error text.
    if validate_bridge_name(&bridge).is_err() {
        return Err(CliFail::new(
            "bad_args",
            format!("bad bridge name {bridge} (§4.5 slug rules, reserved words)"),
        )
        .into());
    }
    let rel = format!("bridges/{bridge}/desired.toml");
    if store.exists(&rel) {
        return Err(format!("bridge {bridge} already exists").into());
    }
    // Atomic rejection: validate metadata BEFORE constructing or writing anything.
    let actor = actor(a);
    let reason = reason(a);
    let msg = format!("bridge new: {bridge}");
    validate_commit_meta(&msg, &actor, &reason)?;
    let mut t = toml::map::Map::new();
    t.insert("bridge".into(), bridge.clone().into());
    let mut d = toml::map::Map::new();
    // the definition name is data, never a code default (§11): the flag is required
    d.insert(
        "name".into(),
        opt(a, "--definition")
            .ok_or_else(|| CliFail::new("usage", "usage: --definition <name>"))?
            .into(),
    );
    d.insert("revision".into(), toml::Value::Integer(0));
    t.insert("definition".into(), d.into());
    let mut m = toml::map::Map::new();
    m.insert("name".into(), opt(a, "--model").unwrap_or("unknown".into()).into());
    m.insert(
        "sha256".into(),
        // §4.4 shape: model.sha256 must be 64 hex — placeholder is zeros, not prose.
    opt(a, "--model-sha").unwrap_or_else(|| "0".repeat(64)).into(),
    );
    t.insert("model".into(), m.into());
    let mut l = toml::map::Map::new();
    l.insert(
        "exe".into(),
        opt(a, "--exe")
            .ok_or_else(|| CliFail::new("usage", "usage: --exe"))?
            .into(),
    );
    l.insert("cwd".into(), opt(a, "--cwd").unwrap_or_else(|| ".".into()).into());
    l.insert(
        "argv".into(),
        toml::Value::Array(opts(a, "--argv").into_iter().map(toml::Value::String).collect()),
    );
    t.insert("launch".into(), l.into());
    let mut e = toml::map::Map::new();
    for kv in opts(a, "--env") {
        if let Some((k, v)) = kv.split_once('=') {
            e.insert(k.into(), v.into());
        }
    }
    t.insert("env".into(), e.into());
    let mut p = toml::map::Map::new();
    p.insert(
        "start_delay_s".into(),
        toml::Value::Float(opt(a, "--start-delay").and_then(|v| v.parse().ok()).unwrap_or(0.0)),
    );
    p.insert(
        "heartbeat_s".into(),
        toml::Value::Float(opt(a, "--heartbeat").and_then(|v| v.parse().ok()).unwrap_or(30.0)),
    );
    p.insert(
        "max_line_bytes".into(),
        toml::Value::Integer(opt(a, "--max-line").and_then(|v| v.parse().ok()).unwrap_or(4096)),
    );
    t.insert("policy".into(), p.into());
    store.write_uncommitted(&rel, toml::to_string_pretty(&toml::Value::Table(t))?.as_bytes())?;
    let commit = store.commit_files(
        &[rel.as_str()],
        &msg,
        &actor,
        &reason,
    )?;
    print_ok(&serde_json::json!({"bridge": bridge, "commit": commit, "revision": store.staged_revision_of(&rel)?}))?;
    Ok(())
}

fn c_bridge_set(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let bridge = opt(a, "--bridge").ok_or_else(|| CliFail::new("usage", "usage: --bridge"))?;
    let rel = format!("bridges/{bridge}/desired.toml");
    if !store.exists(&rel) {
        return Err(CliFail::new("no_such_bridge", format!("no bridge {bridge}")).into());
    }
    let actor = actor(a);
    let reason = reason(a);
    // Atomic rejection: reject invalid actor/reason before reading or mutating; the full
    // subject (which includes user-supplied change text) is validated again before the write.
    validate_commit_meta(&format!("bridge {bridge}: set"), &actor, &reason)?;
    let desired_src = read_user_str(&store, &rel)?;
    let mut v: toml::Value = desired_src.parse()?;
    let mut changed = vec![];
    {
        let t = v.as_table_mut().ok_or("desired.toml is not a table")?;
        for kv in opts(a, "--env") {
            if let Some((k, val)) = kv.split_once('=') {
                let e = t
                    .entry("env")
                    .or_insert_with(|| toml::Value::Table(Default::default()));
                e.as_table_mut()
                    .ok_or("env is not a table")?
                    .insert(k.into(), val.into());
                changed.push(format!("env {k}"));
            }
        }
        for k in opts(a, "--del-env") {
            if let Some(e) = t.get_mut("env").and_then(|e| e.as_table_mut()) {
                e.remove(&k);
                changed.push(format!("env -{k}"));
            }
        }
        for x in opts(a, "--argv-append") {
            let argv = t
                .entry("launch")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .ok_or("launch is not a table")?
                .entry("argv")
                .or_insert_with(|| toml::Value::Array(vec![]));
            argv.as_array_mut().ok_or("argv is not an array")?.push(x.clone().into());
            changed.push(format!("argv +{x}"));
        }
        if let Some(j) = opt(a, "--argv-json") {
            let arr: Vec<String> = serde_json::from_str(&j)?;
            t.entry("launch")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .ok_or("launch")?
                .insert("argv".into(), toml::Value::Array(arr.into_iter().map(toml::Value::String).collect()));
            changed.push("argv set".into());
        }
    }
    if changed.is_empty() {
        return Err("nothing to change (--env/--del-env/--argv-append/--argv-json)".into());
    }
    let msg = format!("bridge {bridge}: {}", changed.join(", "));
    validate_commit_meta(&msg, &actor, &reason)?;
    store.write_uncommitted(&rel, toml::to_string_pretty(&v)?.as_bytes())?;
    // ONE commit per mutation (§5.1), with what changed in the subject line
    let commit = store.commit_files(
        &[rel.as_str()],
        &msg,
        &actor,
        &reason,
    )?;
    print_ok(&serde_json::json!({"bridge": bridge, "commit": commit, "changed": changed, "revision": store.staged_revision_of(&rel)?}))?;
    Ok(())
}

// P2 policy defaults for fields desired.toml does not yet carry (desired may override each).
const DEFAULT_MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_DRAIN_TIMEOUT_S: f64 = 30.0;
const DEFAULT_BACKOFF_INITIAL_S: f64 = 1.0;
const DEFAULT_BACKOFF_MAX_S: f64 = 60.0;
const DEFAULT_BACKOFF_FACTOR: f64 = 2.0;
const DEFAULT_CRASH_LOOP_LIMIT: u32 = 5;

fn toml_scalar_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn toml_to_json(v: Option<&toml::Value>) -> serde_json::Value {
    match v {
        Some(x) => serde_json::to_value(x).unwrap_or_else(|_| serde_json::json!({})),
        None => serde_json::json!({}),
    }
}

/// `ulimits` template pairs: either a TOML table `{ name = "value" }` or an array of
/// `[name, value]` pairs — carried as `Vec<(String, String)>` raw template strings.
fn toml_ulimit_pairs(v: Option<&toml::Value>) -> Vec<(String, String)> {
    match v {
        Some(toml::Value::Table(t)) => t
            .iter()
            .map(|(k, val)| (k.clone(), toml_scalar_string(val)))
            .collect(),
        Some(toml::Value::Array(a)) => a
            .iter()
            .filter_map(|x| {
                x.as_array().and_then(|p| match (p.first(), p.get(1)) {
                    (Some(a), Some(b)) => Some((toml_scalar_string(a), toml_scalar_string(b))),
                    _ => None,
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// server-side build: desired + definition → bundle v2 (§4.4). In M0 the CLI plays the
/// server: this fn is the only writer of the bridge's bundle.json.
///
/// Transitional asymmetry (T3, mirrored in `crates/lem-bridge/src/bundle_store.rs`): `bridge
/// push` writes the bridge-state cache directly through `BridgePaths::persist_bundle`, which
/// delegates to the bridge's authoritative atomic writer (`lem_bridge::bundle_store::
/// persist_bundle` — tmp + fsync + prev rotation + dir-fsync); the authoritative reader is the
/// bridge's `bundle_store::load_bundle`. T8's push-over-transport delivers bundles to the bridge
/// process itself and retires this CLI-side direct write; the on-disk shape stays identical.
///
/// Launch templates stay RAW (`{{ cfg.* }}` etc are carried verbatim; rendering is bridge-side
/// `lem-bridge::render`). Because the seed definition carries no `[launch]` yet, template values
/// fall back to the concrete desired launch values as literal templates. T2 retired the
/// transitional `pre_rendered` field: the bundle carries only raw launch templates, schema,
/// desired config and expected references.
fn build_bundle(store: &Store, bridge: &str) -> R<Bundle> {
    let drel = format!("bridges/{bridge}/desired.toml");
    let d_src = read_user_str(store, &drel)?;
    let d: toml::Value = d_src.parse()?;
    let g = |path: &[&str]| -> Option<String> {
        let mut cur = &d;
        for p in path {
            cur = cur.get(p)?;
        }
        Some(toml_scalar_string(cur))
    };
    let def_name = g(&["definition", "name"]).ok_or("definition.name missing")?;
    let drel_def = format!("definitions/{def_name}/definition.toml");
    let def_src = read_user_str(store, &drel_def)?;
    let def_v: toml::Value = def_src.parse()?;
    // P2/T1 canonical definition revision: sha256(definition.toml ++ extract.toml)[:16], read
    // from the store working tree by lem-store. `[id].version` is display metadata only; the
    // bridge receives the hash inside the bundle and never computes a revision from git.
    let definition_rev = store.definition_unit_rev(&def_name)?;
    // BOM-stripped on read (user-editable config rule): the bundle carries clean spec text;
    // the bridge's parse_spec never sees a BOM from this path.
    let extraction_spec = read_user_str(store, &format!("definitions/{def_name}/extract.toml"))?;

    // concrete desired launch (spike shape) → expected references + cfg view for launch templates
    let concrete_exe = g(&["launch", "exe"]).ok_or("launch.exe missing")?;
    let concrete_cwd = g(&["launch", "cwd"]).unwrap_or_else(|| ".".into());
    let concrete_args: Vec<String> = d
        .get("launch")
        .and_then(|l| l.get("argv"))
        .and_then(|a| a.as_array())
        .map(|arr| arr.iter().map(toml_scalar_string).collect())
        .unwrap_or_default();
    let mut concrete_env = BTreeMap::new();
    if let Some(e) = d.get("env").and_then(|e| e.as_table()) {
        for (k, val) in e {
            concrete_env.insert(k.clone(), toml_scalar_string(val));
        }
    }

    // raw launch template from definition `[launch]` when present; fallback to desired concrete
    // values as literal templates (seed definitions have no [launch] until T2).
    let dl = def_v.get("launch");
    let dl_str = |k: &str| -> Option<String> {
        dl.and_then(|l| l.get(k))
            .and_then(|x| x.as_str())
            .map(str::to_string)
    };
    let dl_args: Option<Vec<String>> = dl
        .and_then(|l| l.get("args"))
        .and_then(|a| a.as_array())
        .map(|arr| arr.iter().map(toml_scalar_string).collect());
    let launch = LaunchTemplate {
        exe: dl_str("exe").unwrap_or_else(|| concrete_exe.clone()),
        args: dl_args.unwrap_or_else(|| concrete_args.clone()),
        cwd: dl_str("cwd").unwrap_or_else(|| concrete_cwd.clone()),
        env_file: dl_str("env_file"),
        user: dl_str("user"),
        ulimits: toml_ulimit_pairs(dl.and_then(|l| l.get("ulimits"))),
        pid_match: dl_str("pid_match"),
    };
    // T2: when the definition carries raw launch templates, the bundle's desired config also
    // exposes the concrete desired-launch cfg view (`exe`/`cwd`/`args`/`env_file`/`user`) so the
    // bridge-side renderer resolves `{{ cfg.exe }}`, `{{ each args }}`, ... against desired values.
    // The desired.toml bytes / config_rev are untouched; this only shapes the bundle payload.
    let mut desired_json = toml_to_json(Some(&d));
    if dl.is_some() {
        if let Some(obj) = desired_json.as_object_mut() {
            obj.insert("exe".into(), concrete_exe.clone().into());
            obj.insert("cwd".into(), concrete_cwd.clone().into());
            obj.insert("args".into(), serde_json::json!(concrete_args.clone()));
            obj.insert(
                "env_file".into(),
                g(&["launch", "env_file"]).unwrap_or_default().into(),
            );
            obj.insert("user".into(), g(&["launch", "user"]).unwrap_or_default().into());
        }
    }
    // expected argv/env as REFERENCES only (secret:<name> / env_file:<path>) for §4.4 drift.
    let expected_rendered = serde_json::json!({
        "exe": concrete_exe,
        "args": concrete_args,
        "cwd": concrete_cwd,
        "env": concrete_env,
    });

    let f = |path: &[&str], dflt: f64| -> f64 {
        g(path).and_then(|s| s.trim().parse().ok()).unwrap_or(dflt)
    };
    let apply = match g(&["policy", "apply"]) {
        None => ApplyPolicy::OnRestart,
        Some(s) => match s.as_str() {
            "hot" => ApplyPolicy::Hot,
            "on_restart" => ApplyPolicy::OnRestart,
            "manual" => ApplyPolicy::Manual,
            other => {
                return Err(format!(
                    "unknown apply policy {other:?} (expected hot|on_restart|manual)"
                )
                .into())
            }
        },
    };
    let crash_loop_limit = g(&["policy", "restart_backoff", "crash_loop_limit"])
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_CRASH_LOOP_LIMIT);
    let max_log_bytes = g(&["policy", "max_log_bytes"])
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_LOG_BYTES);
    let policy = Policy {
        start_delay_s: f(&["policy", "start_delay_s"], 0.0),
        heartbeat_s: f(&["policy", "heartbeat_s"], 30.0),
        max_line_bytes: f(&["policy", "max_line_bytes"], 4096.0) as usize,
        max_log_bytes,
        drain_timeout_s: f(&["policy", "drain_timeout_s"], DEFAULT_DRAIN_TIMEOUT_S),
        restart_backoff: RestartBackoff {
            initial_s: f(
                &["policy", "restart_backoff", "initial_s"],
                DEFAULT_BACKOFF_INITIAL_S,
            ),
            max_s: f(&["policy", "restart_backoff", "max_s"], DEFAULT_BACKOFF_MAX_S),
            factor: f(
                &["policy", "restart_backoff", "factor"],
                DEFAULT_BACKOFF_FACTOR,
            ),
            crash_loop_limit,
        },
        apply,
    };

    // actions.toml / probe.toml ship with definitions optionally (§4.3); carry raw when present.
    let actions_toml = {
        let rel = format!("definitions/{def_name}/actions.toml");
        store.exists(&rel).then(|| read_user_str(store, &rel)).transpose()?
    };
    let probe_toml = {
        let rel = format!("definitions/{def_name}/probe.toml");
        store.exists(&rel).then(|| read_user_str(store, &rel)).transpose()?
    };

    Ok(Bundle {
        bridge: bridge.into(),
        definition: def_name,
        definition_rev,
        config_rev: store.revision_of(&drel)?,
        launch,
        schema: toml_to_json(def_v.get("schema")),
        desired: desired_json,
        extraction_spec,
        model: ModelRef {
            name: g(&["model", "name"]).unwrap_or_else(|| "unknown".into()),
            sha256: g(&["model", "sha256"]).unwrap_or_else(|| "0".repeat(64)),
            path: g(&["model", "path"]),
        },
        policy,
        capabilities: toml_to_json(def_v.get("capabilities")),
        actions_toml,
        probe_toml,
        expected_rendered,
        grant: None,
    })
}

// Transitional CLI write (T3, updated by T4a): `bridge push` plays the server and persists the
// bridge-state cache via `BridgePaths::apply_bundle` — the §4.4 validate-before-apply gate in
// front of the SAME atomic writer + prev
// rotation as `lem_bridge::bundle_store`). The bridge's boot loader tolerates the on-disk
// file identically (`load_bundle` reads `bundle.json` only, degraded fallback to prev). T8's
// push-over-transport moves delivery into the bridge process and removes this direct write.
fn c_bridge_push(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let bridge = opt(a, "--bridge").ok_or_else(|| CliFail::new("usage", "usage: --bridge"))?;
    // §4.5: --bridge is a filesystem path segment for the state cache too — gate it here, not
    // only inside the writer (review B3).
    if validate_bridge_name(&bridge).is_err() {
        return Err(CliFail::new(
            "bad_args",
            format!("bad bridge name {bridge} (§4.5 slug rules, reserved words)"),
        )
        .into());
    }
    let b = build_bundle(&store, &bridge)?;
    let paths = BridgePaths {
        state_root: state_path(a),
    };
    // §4.4 validate-before-apply LIVE (review B1): invalid bundle ⇒ error record, NOTHING
    // persisted (apply_bundle validates before the atomic writer runs).
    paths.apply_bundle(&b).map_err(|e| {
        // round-2 W9: only VALIDATION rejections are data errors (§12.5 exit 2); flock/IO
        // failures stay internal (1) so operators see the right class.
        let msg = e.to_string();
        if msg.starts_with("bundle rejected by validation") {
            CliFail::new("bundle_invalid", msg)
        } else {
            CliFail::new("internal", msg)
        }
    })?;
    print_ok(&serde_json::json!({
        "bridge": bridge,
        "bundle_sha256": b.content_sha256(),
        "config_rev": b.config_rev,
        "definition_rev": b.definition_rev,
        "persisted_at": paths.bundle(&bridge).display().to_string(),
    }))?;
    Ok(())
}

fn c_bridge_run(a: &[String]) -> R<()> {
    let bridge = opt(a, "--bridge").ok_or_else(|| CliFail::new("usage", "usage: --bridge"))?;
    if validate_bridge_name(&bridge).is_err() {
        return Err(CliFail::new(
            "bad_args",
            format!("bad bridge name {bridge} (§4.5 slug rules, reserved words)"),
        )
        .into());
    }
    let state = state_path(a);
    let paths = BridgePaths {
        state_root: state.clone(),
    };
    // BOOT PATH (§4.4): load the PERSISTED bundle through the single authoritative loader
    // (`lem_bridge::bundle_store::load_bundle`) — never the store — so an offline bridge starts
    // its engine exactly like an online one. Corrupt current + valid prev degrades explicitly
    // with the "degraded: using previous bundle" marker; both corrupt ⇒ Err; missing ⇒ None.
    // `--online` adds the server half (artifact publish + run-record commit).
    let loaded = paths
        .load_bundle(&bridge)?
        .ok_or("no persisted bundle: `lem bridge push` first (§4.4)")?;
    let bundle_degraded = loaded.degraded;
    let degraded_marker = loaded.degraded_marker().map(str::to_string);
    let bundle = loaded.bundle;
    let secrets = opt(a, "--secrets")
        .map(PathBuf::from)
        .unwrap_or_else(|| state.join("secrets"));
    let online = a.iter().any(|x| x == "--online");
    let actor = actor(a);
    let reason = reason(a);
    if online {
        // Atomic rejection: refuse bad actor/reason before spawning or mutating anything.
        validate_commit_meta("run record", &actor, &reason)?;
    }
    let started_at = now_utc();
    // Render bridge-side before spawning (same §11 renderer run_bridge applies); this also gives
    // the run record its concrete engine_path without any pre-rendered bundle field.
    let rendered = render_launch(&bundle)?;
    let outcome = run_bridge(&bundle, &paths, secrets.exists().then_some(secrets.as_path()))
        .map_err(|e| {
            // a persisted bundle refused by the §4.4 boot gate is a data error too (exit 2)
            let msg = e.to_string();
            if msg.contains("failed validation at boot") || msg.contains("bundle_sha_mismatch") {
                CliFail::new("bundle_invalid", msg)
            } else {
                CliFail::new("internal", msg)
            }
        })?;
    let ended_at = now_utc();
    let mut out = serde_json::json!({
        "bridge": bridge, "run_id": outcome.run_id, "records": outcome.records,
        "exit_code": outcome.exit_code, "crash_class": outcome.crash_class,
        "online": online, "wal": paths.wal(&bridge).display().to_string(),
        "bundle_sha256": bundle.content_sha256(),
        "bundle_degraded": bundle_degraded,
    });
    if let Some(marker) = degraded_marker {
        out["bundle_degraded_marker"] = serde_json::Value::String(marker);
    }
    if online {
        let msg = format!(
            "run {}: exit {:?} ({} records)",
            outcome.run_id, outcome.exit_code, outcome.records
        );
        // Validate full subject + metadata BEFORE artifact publish/index append/meta write.
        validate_commit_meta(&msg, &actor, &reason)?;
        let artifacts = artifacts_path(a);
        let sha = put_artifact(&artifacts, &outcome.artifact_bytes)?;
        let store = open_store(a)?;
        let open = RunOpen {
            kind: "open",
            run_id: outcome.run_id.clone(),
            engine_id: bridge.clone(),
            config_rev: bundle.config_rev.clone(),
            definition_rev: bundle.definition_rev.clone(),
            model_sha256: bundle.model.sha256.clone(),
            started_at: started_at.clone(),
            engine_path: rendered.exe.clone(),
        };
        let close = RunClose {
            kind: "close",
            run_id: outcome.run_id.clone(),
            engine_id: bridge.clone(),
            ended_at: ended_at.clone(),
            exit_code: outcome.exit_code,
            crash_class: outcome.crash_class.clone(),
            artifact_sha256: sha.clone(),
            records: outcome.records,
        };
        store.append_index(&bridge, &serde_json::to_value(&open)?)?;
        store.append_index(&bridge, &serde_json::to_value(&close)?)?;
        let meta_rel = format!("bridges/{bridge}/history/runs/{}/meta.json", outcome.run_id);
        let meta = serde_json::json!({
            "open": open, "close": close,
            "bundle_sha256": bundle.content_sha256(),
            "definition": bundle.definition,
        });
        store.write_uncommitted(&meta_rel, serde_json::to_vec_pretty(&meta)?.as_slice())?;
        let idx_rel = format!("bridges/{bridge}/history/index.jsonl");
        let commit = store.commit_files(
            &[idx_rel.as_str(), meta_rel.as_str()],
            &msg,
            &actor,
            &reason,
        )?;
        out["artifact_sha256"] = sha.into();
        out["run_commit"] = commit.into();
    }
    print_ok(&out)?;
    if outcome.exit_code != Some(0) {
        return Err(format!("engine exited with {:?}", outcome.exit_code).into());
    }
    Ok(())
}

// ---------------------------------------------------------------- tools doors (§12.5)

fn c_tools_describe(a: &[String]) -> R<()> {
    let name = pos(a, 2)
        .into_iter()
        .next()
        .ok_or_else(|| CliFail::new("usage", "usage: tools describe <name>"))?;
    match lem_registry::tools().into_iter().find(|t| t.name == name) {
        Some(t) => {
            print_ok(&serde_json::to_value(t)?)?;
            Ok(())
        }
        None => Err(CliFail::new("unknown_tool", format!("unknown tool {name}")).into()),
    }
}

fn c_tools_run(a: &[String]) -> R<()> {
    let ps = pos(a, 2);
    let name = ps
        .first()
        .cloned()
        .ok_or_else(|| CliFail::new("usage", "usage: tools run <name> [json]"))?;
    let args: serde_json::Value = match ps.get(1) {
        Some(j) => serde_json::from_str(j)?,
        None => serde_json::json!({}),
    };
    let store = open_store(a)?;
    c_emit(lem_registry::call(&name, &args, &store, &artifacts_path(a)))
}

fn c_tools_render(a: &[String]) -> R<()> {
    // §12.5: `interface/tools.json` is a committed rendering in the store. `--commit` renders,
    // stages and commits it THROUGH lem-store so the §5.1 actor/reason/Lem-Revision trailers
    // apply; the plain `--out` path remains the uncommitted write used by tools.json checks.
    let commit_flag = a.iter().any(|x| x == "--commit");
    if commit_flag && a.iter().any(|x| x == "--out") {
        // --commit always targets interface/tools.json: the two destination flags conflict.
        return c_emit(serde_json::json!({
            "ok": false,
            "error": {
                "code": "bad_args",
                "message": "--out cannot be combined with --commit (--commit always targets interface/tools.json)",
                "hint": "use `lem tools render --out <path>` (uncommitted) or `lem tools render --commit`",
            }
        }));
    }
    if commit_flag {
        let store = open_store(a)?;
        let rel = "interface/tools.json";
        let actor = actor(a);
        let reason = reason(a);
        let msg = "interface: tools.json rendering (§5)";
        // Atomic rejection: validate metadata BEFORE writing interface/tools.json.
        validate_commit_meta(msg, &actor, &reason)?;
        store.write_uncommitted(rel, lem_registry::render_json().as_bytes())?;
        let commit = store.commit_files(
            &[rel],
            msg,
            &actor,
            &reason,
        )?;
        let revision = store.staged_revision_of(rel)?;
        print_ok(&serde_json::json!({
            "interface": rel,
            "path": store.path.join(rel).display().to_string(),
            "commit": commit,
            "revision": revision,
        }))?;
        return Ok(());
    }
    let out = opt(a, "--out").unwrap_or_else(|| "interface/tools.json".into());
    let p = PathBuf::from(out);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, lem_registry::render_json())?;
    emit(&mut std::io::stdout().lock(), &format!("wrote {}\n", p.display()))?;
    Ok(())
}

fn c_call(a: &[String], tool: &str, args: &serde_json::Value) -> R<()> {
    let store = open_store(a)?;
    c_emit(lem_registry::call(tool, args, &store, &artifacts_path(a)))
}

fn c_emit(out: serde_json::Value) -> R<()> {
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
