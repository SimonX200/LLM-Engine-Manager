//! bridge new/set/push/run CLI commands + bundle builder — moved verbatim out of `src/main.rs` (T4c).

use crate::{CliFail, R, actor, artifacts_path, open_store, opt, opts, print_ok, read_user_str, reason, state_path};
use lem_bridge::BridgePaths;
use lem_bridge::render::render_launch;
use lem_bridge::run_bridge;
use lem_proto::ApplyPolicy;
use lem_proto::Bundle;
use lem_proto::LaunchTemplate;
use lem_proto::ModelRef;
use lem_proto::Policy;
use lem_proto::RestartBackoff;
use lem_proto::RunClose;
use lem_proto::RunOpen;
use lem_proto::now_utc;
use lem_proto::validate_bridge_name;
use lem_store::Store;
use lem_store::put_artifact;
use lem_store::validate_commit_meta;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub(crate) fn c_bridge_new(a: &[String]) -> R<()> {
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

pub(crate) fn c_bridge_set(a: &[String]) -> R<()> {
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
pub(crate) fn c_bridge_push(a: &[String]) -> R<()> {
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

pub(crate) fn c_bridge_run(a: &[String]) -> R<()> {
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
