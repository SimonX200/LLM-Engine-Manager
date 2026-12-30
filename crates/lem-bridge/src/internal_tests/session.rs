//! §6 line-cap unit test moved verbatim out of the former `lib.rs` inline `mod tests` (T4c).
//! `cap_line` is crate-internal ingest machinery, so this stays a unit test in
//! `src/internal_tests/`; `use super::*` resolves against `session.rs` (the owner).
use super::*;

#[test]
fn cap_line_is_byte_based_and_utf8_safe() {
    // exactly at the cap → no marker
    let (trunc, out) = cap_line(&"x".repeat(100), 100);
    assert!(!trunc);
    assert_eq!(out, "x".repeat(100));
    // cap + 1 → marker with N = 1 byte removed
    let (trunc, out) = cap_line(&"x".repeat(101), 100);
    assert!(trunc);
    assert_eq!(out, format!("{} [truncated 1 bytes]", "x".repeat(100)));
    // multibyte: 60 × "é" = 120 bytes, cap 100 → cut on a char boundary, N byte-correct
    let s = "é".repeat(60);
    assert_eq!(s.len(), 120);
    let (trunc, out) = cap_line(&s, 100);
    assert!(trunc);
    let cut = out.strip_suffix(" [truncated 20 bytes]").expect("byte-correct marker");
    assert_eq!(cut.len(), 100);
    assert_eq!(cut.chars().count(), 50);
    assert!(cut.chars().all(|c| c == 'é'));
    // a cap landing mid-character snaps down to the boundary below (101 → 100)
    let (trunc, out) = cap_line(&s, 101);
    assert!(trunc);
    let cut = out.strip_suffix(" [truncated 20 bytes]").expect("boundary snap-down");
    assert_eq!(cut.len(), 100);
}

// ---------------------------------------------------------------- T4 review wave (W4 + W5)

use crate::paths::BridgePaths;
use crate::session::{
    prepare_session, run_session, PrepareError, SessionRequest, SESSION_FAULT_WAL_LINE,
};
use crate::test_fixtures::TempDir;
use lem_proto::{ApplyPolicy, Bundle, LaunchTemplate, ModelRef, Policy, RestartBackoff};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// prepare_session's error as a string (PrepareError has no Debug/Display — test-side fmt).
fn prepare_err_str(e: PrepareError) -> String {
    match e {
        PrepareError::Failed(s) => s,
        PrepareError::MissingSecrets { missing } => format!("missing: {missing:?}"),
    }
}

/// Literal-launch drill bundle for the session-internal drills: `/bin/sh -c <script>`, no env
/// refs, high heartbeat (no gap markers can interleave inside a short burst). `prepare_session`
/// does NOT run the validate gate, so the minimal shape is sufficient here.
fn drill_bundle(bridge: &str, script: &str) -> Bundle {
    Bundle {
        bridge: bridge.into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "deadbeefdeadbeef".into(),
        launch: LaunchTemplate {
            exe: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: "/".into(),
            env_file: None,
            user: None,
            ulimits: vec![],
            pid_match: None,
        },
        schema: serde_json::json!({"args": [], "env": [], "request": []}),
        desired: serde_json::json!({"bridge": bridge, "env": {}}),
        extraction_spec: "[level.default]\nregex = 'x'\n".into(),
        model: ModelRef {
            name: "drill-model".into(),
            sha256: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
            path: None,
        },
        policy: Policy {
            start_delay_s: 0.0,
            heartbeat_s: 5.0,
            max_line_bytes: 4096,
            max_log_bytes: 64 * 1024 * 1024,
            drain_timeout_s: 2.0,
            restart_backoff: RestartBackoff {
                initial_s: 0.1,
                max_s: 1.0,
                factor: 2.0,
                crash_loop_limit: 3,
            },
            apply: ApplyPolicy::OnRestart,
        },
        capabilities: serde_json::json!({}),
        actions_toml: None,
        probe_toml: None,
        expected_rendered: serde_json::json!({}),
        grant: None,
    }
}

/// T4 W4 drill: a per-LINE WAL write failure must fail the session (the WAL is the durable
/// truth — phantom records are never reported), count only what HIT THE FILE, and orphan
/// nothing. The fault seam (`SESSION_FAULT_WAL_LINE`, cfg(test)-only) makes the Nth WAL line
/// write fail synthetically — a mid-stream chmod drill would race, and the file-level open
/// failure is already drilled (s9 / wal-orphan). The terminal-status plumbing for a session
/// Err is pinned separately by s9 (the SAME error path carries it).
#[test]
fn wal_line_write_failure_fails_the_session_and_counts_only_persisted_records() {
    let tmp = TempDir::new("wal-line-fault");
    let paths = BridgePaths {
        state_root: tmp.path().join("state"),
    };
    let marker = format!("lem-w4-orphan-probe-{}", std::process::id());
    // three lines, then a short stay so an orphan (if one existed) would still be visible
    let b = drill_bundle(
        "wal-line-fault",
        &format!("echo a; echo b; echo c; sleep 0.3; exit 0 # {marker}"),
    );
    let prepared = match prepare_session(&b, &paths, None) {
        Ok(p) => p,
        Err(e) => panic!("prepare must succeed: {}", prepare_err_str(e)),
    };

    // fault the SECOND WAL line write (1-based)
    SESSION_FAULT_WAL_LINE.store(2, Ordering::SeqCst);
    let outcome = run_session(SessionRequest {
        bundle: &b,
        paths: &paths,
        prepared: &prepared,
        stop: None,
        drain_timeout: Duration::ZERO,
        on_event: None,
        collect_artifact: false,
    });
    SESSION_FAULT_WAL_LINE.store(0, Ordering::SeqCst);

    let e = outcome
        .err()
        .unwrap_or_else(|| panic!("the WAL line failure must fail the session"));
    let msg = e.to_string();
    assert!(msg.contains("WAL"), "the error must name the WAL failure: {msg}");

    // persisted < emitted: the engine printed 3 lines; only the ones that HIT THE FILE are
    // in the WAL (line 2 was refused) — 2 < 3, and the refused line leaves a seq hole.
    let wal = paths
        .wal("wal-line-fault")
        .join(format!("{}.jsonl", prepared.run_id));
    let txt = std::fs::read_to_string(&wal).unwrap();
    let recs: Vec<serde_json::Value> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(recs.len(), 2, "only persisted lines hit the WAL: {txt}");
    let raws: Vec<&str> = recs.iter().map(|r| r["raw"].as_str().unwrap()).collect();
    assert_eq!(raws, vec!["a", "c"], "the refused line leaves a hole: {raws:?}");
    let seqs: Vec<u64> = recs.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![1, 3], "seq stays monotonic across the hole: {seqs:?}");

    // no orphan: the engine exited on its own and run_session reaped it BEFORE returning the
    // Err (reap precedes the WAL-error check by construction) — fail-closed marker scan.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        assert!(
            !proc_cmdline_contains(&marker),
            "engine was ORPHANED by the WAL line failure — marker still alive in /proc"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// T4 W5 drill (WAL site): a planted symlink at the per-run WAL path is refused at open
/// (O_NOFOLLOW → ELOOP) — the session fails naming the WAL open, the victim is untouched,
/// and the engine is killed+reaped (the open-failure path's no-orphan contract). The run_id
/// is only known AFTER prepare, so the symlink is planted in between — deterministic.
#[test]
fn wal_file_symlink_is_refused_not_followed() {
    let tmp = TempDir::new("wal-nofollow");
    let paths = BridgePaths {
        state_root: tmp.path().join("state"),
    };
    let b = drill_bundle("wal-nofollow", "echo up; sleep 0.3; exit 0");
    let prepared = match prepare_session(&b, &paths, None) {
        Ok(p) => p,
        Err(e) => panic!("prepare must succeed: {}", prepare_err_str(e)),
    };

    let wal_dir = paths.wal("wal-nofollow");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let victim = tmp.path().join("victim");
    std::fs::write(&victim, b"LEM-W5-WAL-VICTIM").unwrap();
    std::os::unix::fs::symlink(
        &victim,
        wal_dir.join(format!("{}.jsonl", prepared.run_id)),
    )
    .unwrap();

    let outcome = run_session(SessionRequest {
        bundle: &b,
        paths: &paths,
        prepared: &prepared,
        stop: None,
        drain_timeout: Duration::ZERO,
        on_event: None,
        collect_artifact: false,
    });
    let e = outcome
        .err()
        .unwrap_or_else(|| panic!("a symlinked WAL path must fail the session"));
    let msg = e.to_string();
    assert!(msg.contains("open WAL"), "the error must name the WAL open: {msg}");

    // the victim was never written through, and the planted symlink is still in place
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"LEM-W5-WAL-VICTIM",
        "the victim was written through!"
    );
    assert!(
        std::fs::symlink_metadata(wal_dir.join(format!("{}.jsonl", prepared.run_id)))
            .unwrap()
            .file_type()
            .is_symlink(),
        "the planted symlink must remain untouched"
    );
}

/// Any /proc entry whose cmdline carries the marker (mirrors the integration drills).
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
