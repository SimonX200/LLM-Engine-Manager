//! §4.2/§6 session + ingest — the one-shot `run_bridge` integration tests, moved verbatim out
//! of the former `lib.rs` inline `mod tests` (T4c move-only split). They drive the public
//! `run_bridge`/`BridgePaths` surface only, so they live in the crate's `tests/` directory
//! (cargo-test harness `session_run`). Test bodies are unchanged; only the `use` header is
//! re-pointed at the public crate paths.

use lem_bridge::{run_bridge, BridgePaths};
use lem_proto::{
    ApplyPolicy, BridgeState, Bundle, LaunchTemplate, LogRecord, ModelRef, Policy, RecordKind,
    RestartBackoff, TsSource,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

/// RAII temp-dir guard: `/tmp/lem-br-*` is removed even when a test panics mid-way.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lem-br-{tag}-{}-{n}",
            std::process::id()
        ));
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

/// Set one env reference in the desired config (rendered into `Rendered.env_refs` as
/// written) AND declare it in the schema — §4.4 wants desired.env ⊆ schema.env, and the
/// now-live boot gate enforces exactly that.
fn set_env_ref(b: &mut Bundle, key: &str, value: &str) {
    b.schema["env"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"name": key, "type": "string"}));
    b.desired["env"]
        .as_object_mut()
        .expect("desired.env object")
        .insert(key.into(), serde_json::json!(value));
}

/// The spec under test is data, not code (§11): the engine seed from `definitions/`
/// — the only legal source of engine-specific fixtures — plus the generic `[error.oom]`
/// block the seed deliberately leaves out (verify.sh appends it as the M1
/// "rule edit = one commit" step). No engine name appears in this file.
///
/// Selection is explicit, never "whatever sorts first": `LEM_TEST_SEED` names the seed;
/// without an override there must be exactly ONE directory under `definitions/` carrying an
/// `extract.toml` (in this repo that single seed is the default — no engine name may appear
/// in this file, the §11 gate greps `crates/` for them). Ambiguity fails loudly.
fn spec_toml() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let defs = root.join("definitions");
    let path = match std::env::var("LEM_TEST_SEED") {
        Ok(name) => defs.join(name).join("extract.toml"),
        Err(_) => {
            let mut seeds: Vec<PathBuf> = std::fs::read_dir(&defs)
                .unwrap_or_else(|e| panic!("definitions/ at the repo root (§19.1): {e}"))
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir() && p.join("extract.toml").exists())
                .collect();
            assert!(
                seeds.len() == 1,
                "expected exactly one extract.toml seed under definitions/ (or set LEM_TEST_SEED), found {seeds:?}"
            );
            seeds.remove(0).join("extract.toml")
        }
    };
    let mut s =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    // append the generic [error.oom] block only when the seed does not already carry it
    // (a real table header line — the seed's prose may merely mention the name)
    let has_oom = s.lines().any(|l| l.trim_start().starts_with("[error.oom]"));
    if !has_oom {
        s.push_str(
            "\n[error.oom]\nany_of = ['out of memory', 'bad_alloc']\nunless = ['no error']\nevent = \"oom\"\n",
        );
    }
    s
}

fn state_files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = std::fs::read_dir(&d).unwrap_or_else(|err| {
            panic!("state_files_containing fail-closed: read_dir {d:?} failed: {err}")
        });
        for e in rd {
            let e = e.unwrap_or_else(|err| {
                panic!(
                    "state_files_containing fail-closed: read_dir entry in {d:?} failed: {err}"
                )
            });
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let bytes = std::fs::read(&p).unwrap_or_else(|err| {
                    panic!("state_files_containing fail-closed: read {p:?} failed: {err}")
                });
                if String::from_utf8_lossy(&bytes).contains(needle) {
                    hits.push(p);
                }
            }
        }
    }
    hits
}

fn state_files_with_suffix(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = std::fs::read_dir(&d).unwrap_or_else(|err| {
            panic!("state_files_with_suffix fail-closed: read_dir {d:?} failed: {err}")
        });
        for e in rd {
            let e = e.unwrap_or_else(|err| {
                panic!(
                    "state_files_with_suffix fail-closed: read_dir entry in {d:?} failed: {err}"
                )
            });
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.to_string_lossy().ends_with(suffix) {
                out.push(p);
            }
        }
    }
    out
}

/// Bundle v2 fixture for bridge unit tests: raw launch templates are LITERAL templates
/// (no expressions) rendered bridge-side by `render::render_launch`; env references live in
/// `desired.env` and are preserved as written in `Rendered.env_refs`.
fn test_bundle(exe: &str, args: Vec<String>, tag: &str) -> (Bundle, BridgePaths, TempDir) {
    let tmp = TempDir::new(tag);
    let state_root = tmp.path().join("state");
    let env_refs: BTreeMap<String, String> = BTreeMap::new();
    let expected_rendered = serde_json::json!({
        "exe": exe,
        "args": args.clone(),
        "cwd": "/",
        "env": env_refs.clone(),
    });
    let b = Bundle {
        bridge: "unit-test".into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "deadbeefdeadbeef".into(),
        launch: LaunchTemplate {
            exe: exe.into(),
            args,
            cwd: "/".into(),
            env_file: None,
            user: None,
            ulimits: vec![],
            pid_match: None,
        },
        schema: serde_json::json!({"args": [], "env": [], "request": []}),
        desired: serde_json::json!({"bridge": "unit-test", "env": {}}),
        extraction_spec: spec_toml(),
        model: ModelRef {
            name: "test".into(),
            sha256: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
            path: None,
        },
        policy: Policy {
            start_delay_s: 0.0,
            heartbeat_s: 0.3,
            max_line_bytes: 4096,
            max_log_bytes: 64 * 1024 * 1024,
            drain_timeout_s: 30.0,
            restart_backoff: RestartBackoff {
                initial_s: 1.0,
                max_s: 60.0,
                factor: 2.0,
                crash_loop_limit: 5,
            },
            apply: ApplyPolicy::OnRestart,
        },
        capabilities: serde_json::json!({}),
        actions_toml: None,
        probe_toml: None,
        expected_rendered,
        grant: None,
    };
    (b, BridgePaths { state_root }, tmp)
}

/// T3 mode gate (§4.4): secrets-dir entries must be owner-readable with group/other bits
/// clear (0400/0600 ok) or resolution fails closed `secret_mode`.
fn write_secret_file(path: &Path, content: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn cr_rewrites_share_one_seq_as_updates() {
    let (mut b, paths, _tmp) = test_bundle(
        "/bin/sh",
        vec![
            "-c".into(),
            "printf 'load: 1%%\\rload: 2%%\\rload: 3%%\\nnext line\\n'".into(),
        ],
        "cr",
    );
    b.bridge = "cr-test".into();
    let o = run_bridge(&b, &paths, None).unwrap();
    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let lines: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 4, "3 CR updates on physical line 1 + next physical line");
    // §6.1: all three records of one physical line share seq 1; the next physical line gets
    // seq 2 and its first record must reset update_idx to 0 (omitted on the wire).
    assert_eq!(lines.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 1, 1, 2]);
    assert_eq!(
        lines.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(),
        vec!["load: 1%", "load: 2%", "load: 3%", "next line"]
    );
    assert_eq!(
        lines.iter().map(|r| r.kind).collect::<Vec<_>>(),
        vec![RecordKind::Line, RecordKind::Update, RecordKind::Update, RecordKind::Line]
    );
    // §4.4/§6.1 dedup key (run_id, seq, update_idx): 0 for the physical line's first
    // record, n for its n-th `\r` update sharing the same seq; resets per line.
    assert_eq!(
        lines.iter().map(|r| r.update_idx).collect::<Vec<_>>(),
        vec![0, 1, 2, 0]
    );
    assert_eq!(
        lines.iter().map(|r| r.definition_rev.as_str()).collect::<Vec<_>>(),
        vec!["0123456789abcdef"; 4]
    );
    // Wire pins: update_idx 0 is OMITTED; updates carry exact increasing `"update_idx":n`.
    let vals: Vec<serde_json::Value> = txt
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        !vals[0].as_object().unwrap().contains_key("update_idx"),
        "first record of physical line 1 must omit update_idx 0: {}",
        vals[0]
    );
    assert_eq!(vals[1]["update_idx"], serde_json::json!(1), "{}", vals[1]);
    assert_eq!(vals[2]["update_idx"], serde_json::json!(2), "{}", vals[2]);
    assert!(
        !vals[3].as_object().unwrap().contains_key("update_idx"),
        "first record of physical line 2 must omit update_idx 0: {}",
        vals[3]
    );
    assert!(vals[1].to_string().contains("\"update_idx\":1"));
    assert!(vals[2].to_string().contains("\"update_idx\":2"));
}

#[test]
fn silence_produces_gap_marker() {
    let (mut b, paths, _tmp) = test_bundle(
        "/bin/sh",
        vec!["-c".into(), "echo a; sleep 0.7; echo b".into()],
        "gap",
    );
    b.bridge = "gap-test".into();
    let o = run_bridge(&b, &paths, None).unwrap();
    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let kinds: Vec<RecordKind> = recs.iter().map(|r| r.kind).collect();
    assert_eq!(kinds.first(), Some(&RecordKind::Line));
    assert_eq!(kinds.last(), Some(&RecordKind::Line));
    let gaps: Vec<&LogRecord> = recs.iter().filter(|r| r.kind == RecordKind::Gap).collect();
    assert!(
        !gaps.is_empty() && kinds[1..kinds.len() - 1].iter().all(|k| *k == RecordKind::Gap),
        "{:#?}",
        kinds
    );
    assert_eq!(recs.len(), gaps.len() + 2, "line, gaps…, line only");
    let mut gap_seqs = Vec::new();
    for g in &gaps {
        // §6: the gap marker is {"level":"gap","idle_s":N} — never a log level
        assert_eq!(g.level, "gap", "gap record must carry level=gap");
        assert_eq!(g.raw, "", "gap marker has no raw line");
        assert!(g.ts_native.is_none(), "gap marker must not carry ts_native");
        // §4.4/W3: update_idx is NEVER present on gap records (0 omitted on the wire).
        assert_eq!(g.update_idx, 0, "gap record must carry update_idx 0: {g:?}");
        let gap_json = serde_json::to_string(g).unwrap();
        assert!(
            !gap_json.contains("update_idx"),
            "gap wire record must omit update_idx entirely: {gap_json}"
        );
        assert_eq!(g.definition_rev, "0123456789abcdef", "gap carries string definition_rev");
        let idle = g.idle_s.expect("gap record must carry idle_s");
        assert!(idle >= b.policy.heartbeat_s, "idle_s {idle} < heartbeat {}", b.policy.heartbeat_s);
        gap_seqs.push(g.seq);
    }
    // gap seqs are distinct from each other and from the line seqs
    let mut all_seqs: Vec<u64> = recs.iter().map(|r| r.seq).collect();
    all_seqs.sort_unstable();
    all_seqs.dedup();
    assert_eq!(all_seqs.len(), recs.len(), "gap seqs must be distinct");
    assert_eq!(gap_seqs.len(), gaps.len());
}

/// §6 gap purity: a gap marker is `{"level":"gap","idle_s":N}` with raw "", and
/// extraction must not run on it — even a spec whose rules match the empty string may
/// not attach a native timestamp, level, event or fields to the marker.
#[test]
fn gap_marker_is_eventless_even_when_spec_rules_match_empty_string() {
    let (mut b, paths, _tmp) = test_bundle(
        "/bin/sh",
        vec!["-c".into(), "echo a; sleep 0.7; echo b".into()],
        "gap-spec",
    );
    b.bridge = "gap-spec-test".into();
    b.extraction_spec = r#"
[timestamp.empty]
regex = '(?P<stamp>)'
date_from = "run_start"

[level.empty]
regex = '^$'
default_level = "error"

[error.empty]
any_of = ['^$']
event = "ghost_event"

[event.empty]
regex = '(?P<field>)'
fields = { field = "string" }

[metric.empty]
regex = '(?P<v>)'
name = "ghost_metric"
"#
        .into();
    let o = run_bridge(&b, &paths, None).unwrap();
    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let gaps: Vec<&LogRecord> = recs.iter().filter(|r| r.kind == RecordKind::Gap).collect();
    assert!(!gaps.is_empty(), "expected at least one gap marker: {recs:#?}");
    for gap in gaps {
        assert_eq!(gap.level, "gap", "gap level must stay gap");
        assert_eq!(gap.raw, "", "gap raw must stay empty");
        assert!(gap.ts_native.is_none(), "extraction attached ts_native to gap: {gap:?}");
        assert_eq!(gap.ts_source, TsSource::Ingest, "gap ts_source");
        assert!(gap.event.is_none(), "extraction attached event to gap: {gap:?}");
        assert!(gap.fields.is_empty(), "extraction attached fields to gap: {gap:?}");
        assert_eq!(gap.update_idx, 0, "gap must never carry a nonzero update_idx: {gap:?}");
        assert!(
            !serde_json::to_string(gap).unwrap().contains("update_idx"),
            "gap wire record must have no update_idx key: {gap:?}"
        );
        assert!(gap.idle_s.is_some(), "gap marker keeps idle_s");
    }
}

#[test]
fn long_line_truncates_with_marker() {
    let (mut b, paths, _tmp) = test_bundle(
        "/bin/sh",
        vec!["-c".into(), format!("printf '{}\\n'", "x".repeat(10_000))],
        "trunc",
    );
    b.bridge = "trunc-test".into();
    b.policy.max_line_bytes = 100;
    let o = run_bridge(&b, &paths, None).unwrap();
    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let rec: LogRecord = serde_json::from_str(txt.lines().next().unwrap()).unwrap();
    assert!(rec.raw.contains("[truncated 9900 bytes]"), "{}", &rec.raw);
    // §6: the cap is byte-based — the kept part is exactly max_line_bytes bytes
    assert!(
        rec.raw.starts_with(&"x".repeat(100)),
        "cut must keep exactly 100 bytes, got {}",
        rec.raw.len()
    );
    assert_eq!(rec.fields["truncated"], serde_json::json!(true));
}

#[test]
fn missing_secret_refuses_and_never_spawns_engine() {
    let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret");
    b.bridge = "secret-test".into();
    let marker = tmp.path().join("engine-spawn-marker");
    b.launch.args = vec!["-c".into(), format!("touch {}", marker.display())];
    // both kinds of missing ref: the unified status.json shape (review E5) must list them
    // prefixed, sorted and deduped — `secret:<name>` AND `env_file:<path>`
    set_env_ref(&mut b, "API_KEY", "secret:absent_key");
    set_env_ref(&mut b, "ENV_FILE_REF", "env_file:absent.env");
    let e = run_bridge(&b, &paths, None).unwrap_err().to_string();
    assert!(
        e.contains("missing_secret: env_file:absent.env,secret:absent_key"),
        "{e}"
    );

    // refusal happens before spawn: no marker, no pid, no WAL directory or files
    assert!(!marker.exists(), "engine was spawned despite missing secret");
    assert!(!paths.dir("secret-test").join("pid").exists(), "pid file written");
    assert!(
        !paths.wal("secret-test").exists(),
        "WAL dir exists for a refused run"
    );

    let st: serde_json::Value =
        serde_json::from_slice(&std::fs::read(paths.dir("secret-test").join("status.json")).unwrap()).unwrap();
    // W8: on-disk status.json state is the exact BridgeState enum wire name — P4 can consume
    // both the status file and the StatusFrame without mapping drift.
    let enum_wire = serde_json::to_value(BridgeState::WaitingForSecret).unwrap();
    assert_eq!(enum_wire, serde_json::json!("waiting_for_secret"));
    assert_eq!(
        st["state"], enum_wire,
        "status.json state must equal the BridgeState enum wire string: {st}"
    );
    assert_eq!(st["state"], serde_json::json!("waiting_for_secret"));
    // E5 unified shape: EVERY status.json missing entry is prefixed, sorted, deduped
    assert_eq!(
        st["missing"],
        serde_json::json!(["env_file:absent.env", "secret:absent_key"]),
        "status.json missing must carry the unified prefixed shape: {st}"
    );
    // rendered argv keeps the reference, never a resolved value
    let rendered: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.rendered("secret-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(rendered["env"]["API_KEY"], "secret:absent_key");
    assert_eq!(rendered["env"]["ENV_FILE_REF"], "env_file:absent.env");
}

#[test]
fn resolved_secret_reaches_engine_and_state_keeps_only_reference() {
    let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret-ok");
    b.bridge = "secret-ok-test".into();
    set_env_ref(&mut b, "API_KEY", "secret:demo_key");
    let secret_value = "lem-resolved-secret-value";
    let secrets = tmp.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
    let received = tmp.path().join("engine-received.txt");
    b.launch.args = vec![
        "-c".into(),
        format!("printf '%s' \"$API_KEY\" > {}; echo delivered", received.display()),
    ];
    paths.persist_bundle(&b).unwrap();
    let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
    assert_eq!(o.exit_code, Some(0));

    // the engine got the resolved value, not the reference or an empty string
    assert_eq!(std::fs::read_to_string(&received).unwrap(), secret_value);

    // rendered argv and bundle carry the reference only — and no state file leaks the value
    let rendered: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.rendered("secret-ok-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(rendered["env"]["API_KEY"], "secret:demo_key");
    let bundle: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.bundle("secret-ok-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bundle["desired"]["env"]["API_KEY"],
        "secret:demo_key",
        "bundle desired env keeps the reference (no pre_rendered after T2)"
    );
    let leaked = state_files_containing(&paths.state_root, secret_value);
    assert!(leaked.is_empty(), "plaintext secret leaked into state files: {leaked:?}");

    // the engine's stdout record is still present in WAL/artifact (value not printed here)
    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].raw, "delivered");
    let wal_file = paths.wal("secret-ok-test").join(format!("{}.jsonl", o.run_id));
    assert!(wal_file.exists(), "WAL file missing for successful run");
    assert!(!std::fs::read_to_string(&wal_file).unwrap().contains(secret_value));
}

/// §4.4: "Values are additionally scrubbed from log records by the bridge itself,
/// independent of whether the definition's [redact.*] rules happen to catch them."
/// The engine still receives the resolved value in its env (proven by
/// `resolved_secret_reaches_engine_and_state_keeps_only_reference`); its printed log
/// records carry `[redacted]` instead, in both artifact and WAL.
#[test]
fn resolved_secret_printed_to_stdout_and_stderr_must_be_scrubbed_from_log_records() {
    let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret-leak");
    b.bridge = "secret-leak-test".into();
    b.policy.heartbeat_s = 3.0; // no gap: the sleeps below stay well under the heartbeat
    set_env_ref(&mut b, "API_KEY", "secret:demo_key");
    let secret_value = "lem-resolved-secret-value";
    let secrets = tmp.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
    // 3 physical lines: stdout secret line, stderr secret line, plain tail line. The short
    // sleeps make the stdout/stderr interleave deterministic: both channels are read by
    // the bridge and must be scrubbed identically, in order, never dropped.
    b.launch.args = vec![
        "-c".into(),
        "echo \"STDOUT_KEY=$API_KEY\"; sleep 0.2; echo \"STDERR_KEY=$API_KEY\" 1>&2; sleep 0.2; echo \"tail ok\"".into(),
    ];
    paths.persist_bundle(&b).unwrap();
    let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
    assert_eq!(o.exit_code, Some(0));
    assert_eq!(o.records, 3, "exact record count (stdout secret, stderr secret, tail)");

    // rendered argv / bundle still hold references only
    let rendered: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.rendered("secret-leak-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(rendered["env"]["API_KEY"], "secret:demo_key");
    let bundle: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.bundle("secret-leak-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bundle["desired"]["env"]["API_KEY"],
        "secret:demo_key",
        "bundle desired env keeps the reference (no pre_rendered after T2)"
    );

    // §4.4 requires the bridge itself to scrub values from log records
    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let wal_file = paths.wal("secret-leak-test").join(format!("{}.jsonl", o.run_id));
    assert!(wal_file.exists());
    let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
    assert!(!txt.contains(secret_value), "artifact raw leaked secret: {txt}");
    assert!(!wal_txt.contains(secret_value), "WAL raw leaked secret: {wal_txt}");
    // the records are preserved (never dropped), raw order intact, both channels carry marker
    let expected = ["STDOUT_KEY=[redacted]", "STDERR_KEY=[redacted]", "tail ok"];
    let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(recs.len(), expected.len(), "secret-bearing line was dropped: {txt}");
    assert_eq!(recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
    assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(recs[0].raw.contains("[redacted]") && recs[1].raw.contains("[redacted]"));
    let wal_recs: Vec<LogRecord> = wal_txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(wal_recs.len(), expected.len());
    assert_eq!(wal_recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
}

/// §6 line cap cuts THROUGH a long secret-bearing line: because scrubbing happens before
/// cap_line, no prefix of the secret may leak and the [redacted] + [truncated N bytes]
/// markers stay present in both artifact and WAL.
#[test]
fn secret_cut_by_line_cap_leaks_no_prefix_and_keeps_markers() {
    let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret-cap");
    b.bridge = "secret-cap-test".into();
    b.policy.heartbeat_s = 3.0;
    // §4.4 floors require max_line_bytes >= 64; the cap (66) now lands 2 bytes INTO the
    // secret's original span (offset 64), pinning that scrub happens BEFORE cap_line.
    b.policy.max_line_bytes = 76;
    set_env_ref(&mut b, "API_KEY", "secret:demo_key");
    let secret_value = "lem-resolved-secret-value";
    let secrets = tmp.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
    // raw line: 60 A's + pre-<secret>-post; secret starts at byte 64, so cap 66 cuts the
    // RAW span at "le" — a cap-before-scrub implementation would leak that prefix. The
    // scrubbed line is 60A + pre-[redacted]-post = 79 bytes -> cut at 76 removes 3.
    // 76 keeps the full [redacted] marker while still slicing the RAW secret span at
    // exactly 12 bytes — a cap-before-scrub implementation would emit needle[..12].
    b.launch.args = vec![
        "-c".into(),
        format!(
            "printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAApre-%s-post\\n' \"$API_KEY\""
        ),
    ];
    paths.persist_bundle(&b).unwrap();
    let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
    assert_eq!(o.exit_code, Some(0));
    assert_eq!(o.records, 1, "single capped line must stay one record");

    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let wal_file = paths.wal("secret-cap-test").join(format!("{}.jsonl", o.run_id));
    assert!(wal_file.exists());
    let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
    let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let wal_recs: Vec<LogRecord> = wal_txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(recs.len(), 1);
    assert_eq!(wal_recs.len(), 1);
    let expected = format!(
        "{}pre-[redacted]-p [truncated 3 bytes]",
        "A".repeat(60)
    );
    assert_eq!(recs[0].raw, expected, "artifact raw mismatch");
    assert_eq!(wal_recs[0].raw, expected, "WAL raw mismatch");
    assert_eq!(recs[0].fields["truncated"], serde_json::json!(true));
    // the cap intentionally slices the marker itself ("[r") — what matters is that NO
    // secret bytes survive; a half marker leaks nothing.
    assert!(recs[0].raw.starts_with(&"A".repeat(60)), "cut moved content: {}", recs[0].raw);
    assert!(recs[0].raw.contains("[redacted]") && recs[0].raw.contains("[truncated 3 bytes]"), "truncation marker lost: {}", recs[0].raw);
    // Neither the full secret nor any 12-char prefix may appear in artifact or WAL.
    for blob in [txt.as_str(), wal_txt.as_str()] {
        assert!(!blob.contains(secret_value), "secret leaked: {blob}");
        assert!(
            !blob.contains(&secret_value[..12]),
            "secret prefix leaked through cap: {blob}"
        );
    }
}

/// §4.4 T3 env_file model end-to-end through the run path: env_file keys merge into the
/// engine env (comment/blank skipped, first wins, trailing spaces kept verbatim), an
/// explicit secret: entry wins over the env_file value for the same key, and a value read
/// from env_file enters the conservative scrub set -> an engine-printed env_file value is
/// `[redacted]` in BOTH artifact and WAL with no literal anywhere in bridge state.
#[test]
fn env_file_values_resolved_into_engine_env_and_scrubbed_in_wal() {
    let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "envfile-leak");
    b.bridge = "envfile-leak-test".into();
    b.policy.heartbeat_s = 3.0;
    set_env_ref(&mut b, "ENV_FILE_REF", "env_file:probe.env");
    set_env_ref(&mut b, "API_KEY", "secret:demo_key");
    let secret_value = "lem-resolved-secret-value";
    let env_file_value = "lem-env-file-value-91c2";
    let secrets = tmp.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
    write_secret_file(
        &secrets.join("probe.env"),
        "# comment skipped\n\nFILE_KEY=lem-env-file-value-91c2\nFILE_KEY=second-loses\nFILE_TRAIL=kept trailing  \nAPI_KEY=from-env-file\n",
        0o600,
    );
    let received = tmp.path().join("engine-received.txt");
    b.launch.args = vec![
        "-c".into(),
        format!(
            "echo \"FILE_LINE=$FILE_KEY\"; echo \"API_LINE=$API_KEY\"; printf '%s|%s' \"$FILE_TRAIL\" \"$API_KEY\" > {}",
            received.display()
        ),
    ];
    paths.persist_bundle(&b).unwrap();
    let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
    assert_eq!(o.exit_code, Some(0));
    assert_eq!(o.records, 2, "one file-secret line + one secret line");

    // engine received merged env_file key, verbatim trailing spaces, first-wins, secret wins
    let recv = std::fs::read_to_string(&received).unwrap();
    assert_eq!(
        recv,
        format!("kept trailing  |{secret_value}"),
        "env_file merge + secret-over-env_file precedence mismatch"
    );
    assert_eq!(b.desired["env"]["ENV_FILE_REF"], "env_file:probe.env");

    // rendered argv and bundle keep references only; no state file leaks either value
    let rendered: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.rendered("envfile-leak-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(rendered["env"]["ENV_FILE_REF"], "env_file:probe.env");
    assert_eq!(rendered["env"]["API_KEY"], "secret:demo_key");
    let bundle: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.bundle("envfile-leak-test")).unwrap(),
    )
    .unwrap();
    assert_eq!(bundle["desired"]["env"]["ENV_FILE_REF"], "env_file:probe.env");
    assert!(state_files_containing(&paths.state_root, secret_value).is_empty());
    assert!(state_files_containing(&paths.state_root, env_file_value).is_empty());

    let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
    let wal_file = paths.wal("envfile-leak-test").join(format!("{}.jsonl", o.run_id));
    assert!(wal_file.exists(), "WAL file missing for env_file run");
    let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
    for blob in [txt.as_str(), wal_txt.as_str()] {
        assert!(!blob.contains(secret_value), "secret leaked: {blob}");
        assert!(!blob.contains(env_file_value), "env_file value leaked: {blob}");
    }
    let expected = ["FILE_LINE=[redacted]", "API_LINE=[redacted]"];
    let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
    let wal_recs: Vec<LogRecord> = wal_txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(wal_recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
}

/// T4 hardening (final-line race): the engine writes its WHOLE log as one burst and exits
/// within microseconds of the last line — the drain-until-Disconnected loop in `run_session`
/// must capture EVERY line (the pre-repair `rx.recv().is_err()` probe CONSUMED one final line
/// when it raced the readers). The single-write burst maximizes the race window; three
/// iterations pin the invariant with no sleep-based hopes: exactly 50 records, seq 1..=50,
/// in order, in the artifact AND in the WAL (the durable record).
#[test]
fn engine_exiting_right_after_a_50_line_burst_loses_nothing() {
    let burst: String = (0..50).map(|i| format!("line-{i}\\n")).collect();
    for iter in 0..3 {
        let (mut b, paths, _tmp) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), format!("printf '{burst}'")],
            &format!("final-line-{iter}"),
        );
        b.bridge = "final-line-test".into();
        b.policy.heartbeat_s = 3.0; // no gap records can interleave inside the burst
        let o = run_bridge(&b, &paths, None).unwrap();
        assert_eq!(o.exit_code, Some(0), "iteration {iter}");
        assert_eq!(o.crash_class, "ok", "iteration {iter}");
        assert_eq!(o.records, 50, "iteration {iter}: the final-line race lost records");
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.len(), 50, "iteration {iter}: artifact line count");
        assert_eq!(
            recs.iter().map(|r| r.seq).collect::<Vec<_>>(),
            (1..=50).collect::<Vec<_>>(),
            "iteration {iter}: seq run must be exactly 1..=50"
        );
        assert_eq!(
            recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(),
            (0..50).map(|i| format!("line-{i}")).collect::<Vec<_>>(),
            "iteration {iter}: raw order must be line-0..line-49"
        );
        assert!(
            recs.iter().all(|r| r.kind == RecordKind::Line),
            "iteration {iter}: no gap markers inside the burst"
        );
        // the WAL (the durable record) carries the same 50 lines
        let wal = paths.wal("final-line-test").join(format!("{}.jsonl", o.run_id));
        let wal_txt = std::fs::read_to_string(&wal).unwrap();
        assert_eq!(wal_txt.lines().count(), 50, "iteration {iter}: WAL line count");
    }
}

/// Any /proc entry whose cmdline carries the marker (an orphaned engine would for its
/// whole lifetime; a reaped one never shows).
fn proc_cmdline_contains(marker: &str) -> bool {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if raw
                .split(|b| *b == 0)
                .any(|a| String::from_utf8_lossy(a).contains(marker))
            {
                return true;
            }
        }
    }
    false
}

/// T4 hardening (WAL-orphan, one-shot door): when the WAL cannot be opened AFTER the engine
/// is up, `run_session` must kill+reap the child and fail — the spliced `?` used to ORPHAN
/// the engine on IO failure. Sabotage: the WAL path is a REGULAR FILE (deterministic and
/// uid-independent; the per-run WAL FILE path carries the time-derived run_id and cannot be
/// pre-created, so this directory-level equivalent fails `create_dir_all` in the SAME match
/// arm a `File::open` failure rides). Oracle: the engine sleeps 5 s; an orphan would still
/// be alive (marker in its cmdline) long after `run_bridge` returned — the kill+wait is
/// synchronous, so by return time a repaired session leaves nothing behind.
#[test]
fn wal_open_failure_fails_the_session_and_orphans_no_engine() {
    let (mut b, paths, _tmp) = test_bundle("/bin/sh", vec![], "wal-orphan");
    b.bridge = "wal-orphan-test".into();
    b.policy.heartbeat_s = 3.0;
    let marker = format!("lem-wal-orphan-inproc-probe-{}", std::process::id());
    b.launch.args = vec!["-c".into(), format!("sleep 5 # {marker}")];
    // sabotage: bridges/<bridge>/wal as a regular file (run_bridge needs no persisted
    // bundle — it takes the Bundle directly; prepare_session creates the parent itself)
    let wal = paths.wal("wal-orphan-test");
    std::fs::create_dir_all(wal.parent().unwrap()).unwrap();
    std::fs::write(&wal, b"not a directory").unwrap();

    let e = run_bridge(&b, &paths, None).unwrap_err().to_string();
    assert!(e.contains("open WAL"), "the failure must name the WAL open: {e}");
    // an orphan would exec within ~5 ms and carry the marker for 5 s — a 1 s poll is a
    // 100x margin; fail-closed on any sighting.
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        assert!(
            !proc_cmdline_contains(&marker),
            "engine was ORPHANED by the WAL failure — marker still alive in /proc"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn bundle_persist_roundtrip_atomic_prev() {
    let (mut b, paths, tmp) = test_bundle("/bin/true", vec![], "persist");
    b.bridge = "persist-test".into();
    paths.persist_bundle(&b).unwrap();
    let first_bytes = std::fs::read(paths.bundle("persist-test")).unwrap();

    set_env_ref(&mut b, "LEM_UNIT_KEEPALIVE", "1");
    paths.persist_bundle(&b).unwrap();
    let current_bytes = std::fs::read(paths.bundle("persist-test")).unwrap();
    assert_ne!(current_bytes, first_bytes, "second bundle must differ from the first");
    assert_eq!(
        std::fs::read(paths.bundle_prev("persist-test")).unwrap(),
        first_bytes,
        "bundle.prev.json must be byte-identical to the previous bundle.json"
    );
    let loaded = paths.load_bundle("persist-test").unwrap().unwrap();
    assert!(!loaded.degraded && loaded.degraded_marker().is_none());
    assert_eq!(loaded.bundle.desired["env"]["LEM_UNIT_KEEPALIVE"], serde_json::json!("1"));
    assert_eq!(loaded.bundle, b, "persisted bundle roundtrips exactly");
    assert_eq!(paths.load_bundle("ghost").unwrap().map(|_| ()), None);

    // atomic rename leaves no .tmp residue anywhere under bridge-state
    let tmp_files = state_files_with_suffix(&tmp.path().join("state"), ".tmp");
    assert!(tmp_files.is_empty(), "bundle persistence left .tmp residue: {tmp_files:?}");
    assert!(!paths.bundle("persist-test").with_extension("tmp").exists());
}
