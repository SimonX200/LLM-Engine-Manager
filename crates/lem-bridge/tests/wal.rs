//! WAL reader surface (P2/T5): torn-tail recovery, mid-file corruption gates,
//! seq/run integrity, NOFOLLOW read refusal, traversal refusal, run listing.
//! The §6 `max_log_bytes` rotation drill against the real session lands below
//! (added with the session-side rotation enforcement).

use lem_bridge::test_fixtures::TempDir;
use lem_bridge::wal::{latest, runs, validate_run_id, WalError, WalReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Minimal valid LogRecord JSON line — every §6-required field present, so the
/// hand-crafted WALs exercise the reader's gates, not its leniency.
fn rec(run_id: &str, seq: u64, raw: &str) -> String {
    format!(
        r#"{{"run_id":"{run_id}","engine_id":"wal-test","config_rev":"deadbeefdeadbeef","definition_rev":"0123456789abcdef","seq":{seq},"ingest_ts":"2026-01-01T00:00:00.000Z","mono_ns":1,"kind":"line","ts_source":"ingest","level":"info","raw":"{raw}"}}"#
    )
}

/// Fresh state root with `state/bridges/<bridge>/wal/` already created.
fn fresh(tag: &str, bridge: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let state = tmp.path().join("state");
    std::fs::create_dir_all(state.join("bridges").join(bridge).join("wal")).unwrap();
    (tmp, state)
}

fn write_part(state: &Path, bridge: &str, file: &str, bytes: &[u8]) {
    let dir = state.join("bridges").join(bridge).join("wal");
    std::fs::write(dir.join(file), bytes).unwrap();
}

/// The torn tail is the ONLY damage a crash may leave that the reader accepts:
/// the last physical line of the LAST part, unterminated. Everything else that
/// is malformed is a hard error (pinned by `corrupt_mid_file_lines_are_hard_errors`).
#[test]
fn torn_tail_recovers_complete_lines_and_flags() {
    let run = "wal-torn-0123456789";
    let bridge = "wal-torn";

    // (a) three complete lines + a partial tail written mid-crash (no trailing \n):
    // the reader recovers all three, flags the tail with its byte count — never errors.
    let (_tmp, state) = fresh("torn-a", bridge);
    let tail = b"{\"seq\":9,";
    let mut bytes =
        format!("{}\n{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b"), rec(run, 3, "c")).into_bytes();
    bytes.extend_from_slice(tail);
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let reader = WalReader::open(&state, bridge, run).expect("a torn tail must not error");
    assert!(reader.truncated_tail());
    assert_eq!(reader.truncated_tail_bytes(), tail.len() as u64);
    let recs = reader.records().expect("complete lines must scan cleanly");
    assert_eq!(recs.len(), 3);
    assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert_eq!(recs[2].raw, "c");

    // (b) a clean file (trailing \n): no torn tail, zero bytes.
    let (_tmp, state) = fresh("torn-b", bridge);
    let bytes =
        format!("{}\n{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b"), rec(run, 3, "c")).into_bytes();
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let reader = WalReader::open(&state, bridge, run).unwrap();
    assert!(!reader.truncated_tail());
    assert_eq!(reader.truncated_tail_bytes(), 0);
    assert_eq!(reader.records().unwrap().len(), 3);

    // (c) a torn tail in a part that is NOT the last is corruption (rotated parts
    // are closed complete by construction) — hard error at open.
    let (_tmp, state) = fresh("torn-c", bridge);
    let mut p1 = format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).into_bytes();
    p1.extend_from_slice(tail); // part 1 ends mid-line
    write_part(&state, bridge, &format!("{run}.jsonl"), &p1);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec(run, 3, "c")).as_bytes(),
    );
    let err = WalReader::open(&state, bridge, run).unwrap_err();
    assert!(
        matches!(err, WalError::CorruptLine { part: 1, .. }),
        "a torn tail outside the last part must be a hard error: {err}"
    );

    // (d) a file that is ONLY a torn tail: zero records, whole file flagged.
    let (_tmp, state) = fresh("torn-d", bridge);
    write_part(&state, bridge, &format!("{run}.jsonl"), tail);
    let reader = WalReader::open(&state, bridge, run).unwrap();
    assert!(reader.truncated_tail());
    assert_eq!(reader.truncated_tail_bytes(), tail.len() as u64);
    assert!(reader.records().unwrap().is_empty());
}

/// Corruption beyond the torn tail is NEVER tolerated: a newline-terminated line
/// with invalid UTF-8, a NUL byte, broken JSON, or empty content is a hard error
/// naming the line. (The task's `{"seq":9,` example is a torn tail WITHOUT the
/// newline — pinned above; WITH the newline it is this case (c).)
#[test]
fn corrupt_mid_file_lines_are_hard_errors() {
    let run = "wal-corrupt-0123456789";
    let bridge = "wal-corrupt";

    // (a) invalid UTF-8 on line 2 of 3.
    let (_tmp, state) = fresh("corrupt-utf8", bridge);
    let mut bytes = format!("{}\n", rec(run, 1, "a")).into_bytes();
    bytes.extend_from_slice(b"\xff\xfe\xfd\n"); // line 2: invalid UTF-8, terminated
    bytes.extend_from_slice(format!("{}\n", rec(run, 3, "c")).as_bytes());
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    match err {
        WalError::CorruptLine { part, line, .. } => {
            assert_eq!(part, 1);
            assert_eq!(line, 2, "the error must name the corrupt line: {err}");
        }
        other => panic!("invalid UTF-8 must be a CorruptLine error: {other}"),
    }

    // (b) a NUL byte inside a complete line.
    let (_tmp, state) = fresh("corrupt-nul", bridge);
    let mut bytes = format!("{}\n", rec(run, 1, "a")).into_bytes();
    bytes.extend_from_slice(b"trailing\0nul\n");
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    assert!(matches!(err, WalError::CorruptLine { line: 2, .. }), "{err}");

    // (c) newline-terminated but broken JSON (tampering, or a write that died
    // after emitting the newline): hard error, never a tail.
    let (_tmp, state) = fresh("corrupt-json", bridge);
    write_part(&state, bridge, &format!("{run}.jsonl"), b"{\"seq\":1,\n");
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    assert!(matches!(err, WalError::CorruptLine { line: 1, .. }), "{err}");

    // (d) an empty complete line — the writer never mints one; a blank line means
    // something else edited the WAL. Strict on purpose.
    let (_tmp, state) = fresh("corrupt-empty", bridge);
    let bytes = format!("{}\n\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).into_bytes();
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    assert!(matches!(err, WalError::CorruptLine { line: 2, .. }), "{err}");
}

/// seq is monotonic non-decreasing ACROSS the whole run (parts included): a rewind
/// is an error naming seq + line; records sharing a seq (§6.1 \r updates) and seq
/// holes (refused writes, T4 W4) are NOT violations.
#[test]
fn seq_rewind_is_refused_within_and_across_parts() {
    let run = "wal-seq-0123456789";
    let bridge = "wal-seq";

    // (a) within one part: 1, 5, 3 — the rewind errors at line 3, naming seq 3.
    let (_tmp, state) = fresh("seq-a", bridge);
    let bytes =
        format!("{}\n{}\n{}\n", rec(run, 1, "a"), rec(run, 5, "e"), rec(run, 3, "c")).into_bytes();
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    match err {
        WalError::Integrity { part, line, seq, .. } => {
            assert_eq!((part, line, seq), (1, 3, 3), "error must name seq+line: {err}");
        }
        other => panic!("seq rewind must be an Integrity error: {other}"),
    }

    // (b) across parts: part 1 ends at seq 5, part 2 starts at seq 3.
    let (_tmp, state) = fresh("seq-b", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 5, "e")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec(run, 3, "c")).as_bytes(),
    );
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    match err {
        WalError::Integrity { part, line, seq, .. } => {
            assert_eq!((part, line, seq), (2, 1, 3), "{err}");
        }
        other => panic!("cross-part seq rewind must be an Integrity error: {other}"),
    }

    // (c) a seq HOLE (1, 2, 5 — a refused write kept the stream monotonic) scans.
    let (_tmp, state) = fresh("seq-c", bridge);
    let bytes =
        format!("{}\n{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b"), rec(run, 5, "e")).into_bytes();
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let recs = WalReader::open(&state, bridge, run).unwrap().records().unwrap();
    assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2, 5]);
}

/// A file named for one run must never replay records of ANOTHER run (mislabeled
/// file, or a cross-written WAL): run_id mismatch is an integrity error.
#[test]
fn run_id_mismatch_is_refused() {
    let run = "wal-mismatch-0123456789";
    let bridge = "wal-mismatch";
    let (_tmp, state) = fresh("mismatch", bridge);
    let other = "other-run-9999999999";
    let bytes =
        format!("{}\n{}\n", rec(other, 1, "a"), rec(other, 2, "b")).into_bytes();
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let err = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .unwrap_err();
    match err {
        WalError::Integrity { part, line, seq, .. } => {
            assert_eq!((part, line, seq), (1, 1, 1), "{err}");
        }
        other => panic!("run_id mismatch must be an Integrity error: {other}"),
    }
}

/// T4 W5 on the READ side: a planted symlink at a WAL part is refused loudly
/// (O_NOFOLLOW → ELOOP), never followed to the victim — and `runs()` never even
/// offers the symlinked name.
#[test]
fn symlinked_wal_file_on_read_is_refused() {
    let run = "wal-sym-0123456789";
    let bridge = "wal-sym";
    let (tmp, state) = fresh("symlink", bridge);
    // victim: a perfectly valid WAL OUTSIDE the bridge's wal dir
    let victim = tmp.path().join("victim.jsonl");
    let victim_bytes = format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).into_bytes();
    std::fs::write(&victim, &victim_bytes).unwrap();
    std::os::unix::fs::symlink(
        &victim,
        state
            .join("bridges")
            .join(bridge)
            .join("wal")
            .join(format!("{run}.jsonl")),
    )
    .unwrap();

    let err = WalReader::open(&state, bridge, run).unwrap_err();
    match err {
        WalError::Io { ref path, .. } => assert!(
            path.ends_with(format!("{run}.jsonl")),
            "the refusal must name the symlinked part: {err}"
        ),
        other => panic!("a symlinked WAL part must be refused with an IO error: {other}"),
    }
    assert!(
        runs(&state, bridge).is_empty(),
        "symlinked parts must never be offered for replay"
    );
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        victim_bytes,
        "the victim was read through the symlink!"
    );
}

/// Path-traversal refusal: run ids and bridge names are gated BEFORE any path is
/// built — even when the traversed target is readable on disk.
#[test]
fn traversal_run_ids_and_bridges_are_refused() {
    let (_tmp, state) = fresh("trav", "wal-trav");
    // a readable WAL planted at what "../x" WOULD resolve to (wal/../x.jsonl =
    // bridges/wal-trav/x.jsonl): the gate must refuse before any read.
    let outside = state.join("bridges").join("wal-trav").join("x.jsonl");
    std::fs::write(&outside, format!("{}\n", rec("x", 1, "a")).as_bytes()).unwrap();

    for bad_run in ["../x", "a/b", "..", ".", ""] {
        let err = WalReader::open(&state, "wal-trav", bad_run).unwrap_err();
        assert!(
            matches!(err, WalError::Refused(_)),
            "run id {bad_run:?} must be refused before any read: {err}"
        );
    }
    // bridge-side traversal: the §4.5 slug rules refuse; listing stays empty.
    let err = WalReader::open(&state, "../evil", "x").unwrap_err();
    assert!(matches!(err, WalError::Refused(_)), "{err}");
    assert!(runs(&state, "../evil").is_empty());
    assert!(latest(&state, "../evil").is_none());
    // the gate itself:
    assert!(validate_run_id("ok-run-0123456789").is_ok());
    assert!(validate_run_id("../x").is_err());
    assert!(validate_run_id("").is_err());
    assert!(validate_run_id("..").is_err());
    assert!(validate_run_id("a/b").is_err());
    // ".." embedded inside a longer name cannot traverse without a separator: allowed.
    assert!(validate_run_id("foo..bar-0123456789").is_ok());
}

/// `runs()` lists every run (deduplicated across a run's parts, sorted, regular
/// files only); `latest()` picks the newest by part mtime (run ids carry a content
/// hash, not a timestamp — they are NOT chronologically sortable); an unknown run
/// is NoParts, never an empty success.
#[test]
fn runs_lists_sorted_and_latest_picks_newest() {
    let (_tmp, state) = fresh("list", "wal-list");
    let dir = state.join("bridges").join("wal-list").join("wal");
    let run_a = "wal-list-aaaaaaaaaa";
    let run_b = "wal-list-bbbbbbbbbb";
    let run_c = "wal-list-cccccccccc";

    // run-a: base only; run-b: base + rotated part; run-c: ONLY a part file (no
    // base — hand-crafted; runs() must still offer it).
    std::fs::write(
        dir.join(format!("{run_a}.jsonl")),
        format!("{}\n", rec(run_a, 1, "a")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_b}.jsonl")),
        format!("{}\n", rec(run_b, 1, "a")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_b}.jsonl.2")),
        format!("{}\n", rec(run_b, 2, "b")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_c}.jsonl.2")),
        format!("{}\n", rec(run_c, 2, "b")).as_bytes(),
    )
    .unwrap();
    // non-WAL names are ignored; a stray ".jsonl.1" is not a part shape.
    std::fs::write(dir.join("junk.txt"), b"not a wal\n").unwrap();
    std::fs::write(dir.join("wal-list-dddddddddd.jsonl.1"), b"{}\n").unwrap();

    assert_eq!(
        runs(&state, "wal-list"),
        vec![
            run_a.to_string(),
            run_b.to_string(),
            run_c.to_string()
        ],
        "runs() must list every run, sorted, deduplicated across parts"
    );

    // latest: mtime decides — run-a written first, run-b mid, run-c last. The
    // writes above happened in that order, so the mtimes are already ordered; the
    // explicit sleeps make the ordering robust even at coarse mtime granularity.
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(
        dir.join(format!("{run_c}.jsonl.2")),
        format!("{}\n", rec(run_c, 3, "c")).as_bytes(),
    )
    .unwrap();
    let _ = SystemTime::now(); // wall clock observed; ordering rides on write order
    assert_eq!(
        latest(&state, "wal-list").as_deref(),
        Some(run_c),
        "latest() must pick the run whose newest part was modified most recently"
    );

    // a bridge with no runs: empty listing, None; an unknown run: NoParts.
    assert!(runs(&state, "wal-none").is_empty());
    assert!(latest(&state, "wal-none").is_none());
    let err = WalReader::open(&state, "wal-list", "wal-list-zzzzzzzzzz").unwrap_err();
    assert!(matches!(err, WalError::NoParts { .. }), "{err}");
}

/// §6 hard-cap rotation drill (P2/T5) against the REAL one-shot session: the
/// smallest cap a validated bundle can carry (1 MiB — the §4.4 validation floor,
/// `PolicyLimits::default().min_max_log_bytes`; `run_bridge` refuses less, so the
/// task's "tiny cap (e.g. 4 KiB)" is unreachable through the public door — the
/// floor IS the tiny cap here) streams ~17× that in records. The WAL must rotate
/// into many numbered parts, the reader must reassemble the FULL ordered stream
/// across them (seq contiguous, raws exact), and every part must stay ≤ cap + one
/// record line of slack (the pinned WalStream decision: rotation is checked
/// BETWEEN records, so the record that crosses the cap stays in the part it
/// crossed). ≥ 10 parts also pins the reader's NUMERIC part ordering: a
/// lexicographic sort would read `.jsonl.10` before `.jsonl.2` and trip the
/// cross-part seq check.
#[test]
fn rotation_keeps_seq_monotonic_and_loses_nothing() {
    use lem_bridge::{run_bridge, BridgePaths};
    use lem_proto::{ApplyPolicy, Bundle, LaunchTemplate, ModelRef, Policy, RestartBackoff};

    const CAP: u64 = 1 << 20; // the §4.4 validation floor — the smallest enforceable cap
    const LINES: u32 = 48_000;
    let tmp = TempDir::new("wal-rotation");
    let state = tmp.path().join("state");
    let bridge = "wal-rotation";

    // source: 48k short lines (~78 B raw each ≈ 350 B as JSON records ≈ 17 MiB of
    // WAL → ≥ 10 parts at the 1 MiB cap)
    let mut src = String::new();
    for i in 0..LINES {
        src.push_str(&format!("rotation-drill-line-{i:06}-{}\n", "p".repeat(50)));
    }
    let src_path = tmp.path().join("source.jsonl");
    std::fs::write(&src_path, &src).unwrap();
    let src_arg = src_path.to_string_lossy().into_owned();

    let b = Bundle {
        bridge: bridge.into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "deadbeefdeadbeef".into(),
        launch: LaunchTemplate {
            exe: "/bin/cat".into(),
            args: vec![src_arg.clone()],
            cwd: "/".into(),
            env_file: None,
            user: None,
            ulimits: vec![],
            pid_match: None,
        },
        schema: serde_json::json!({"args": [], "env": [], "request": []}),
        desired: serde_json::json!({"bridge": bridge, "env": {}}),
        extraction_spec: "[level.default]\nregex = 'zzz-no-match-zzz'\n".into(),
        model: ModelRef {
            name: "test".into(),
            sha256: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
            path: None,
        },
        policy: Policy {
            start_delay_s: 0.0,
            // cat finishes in about a second: no gap marker can interleave, and the
            // huge heartbeat makes that structurally true, not timing-luck
            heartbeat_s: 300.0,
            max_line_bytes: 4096,
            max_log_bytes: CAP,
            drain_timeout_s: 2.0,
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
        expected_rendered: serde_json::json!({
            "exe": "/bin/cat",
            "args": [src_arg],
            "cwd": "/",
            "env": {},
        }),
        grant: None,
    };
    let paths = BridgePaths {
        state_root: state.clone(),
    };
    let out = run_bridge(&b, &paths, None).expect("the session must succeed");
    assert_eq!(
        out.records,
        LINES as u64,
        "every source line must be persisted across the rotated parts"
    );

    // parts on disk: base first, then numbered — and the base name still works for
    // consumers that read `<run_id>.jsonl` (verify.sh M0 semantics unchanged)
    let wal_dir = state.join("bridges").join(bridge).join("wal");
    let mut parts: Vec<(u32, std::path::PathBuf, u64)> = std::fs::read_dir(&wal_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let no: u32 = if name.ends_with(".jsonl") {
                1
            } else {
                name.rsplit('.').next().unwrap().parse().unwrap()
            };
            let size = e.metadata().unwrap().len();
            (no, e.path(), size)
        })
        .collect();
    parts.sort_by_key(|(no, _, _)| *no);
    assert!(
        parts.len() >= 10,
        "expected ≥ 10 rotated parts at the 1 MiB cap, got {}",
        parts.len()
    );
    assert_eq!(
        parts[0].1,
        wal_dir.join(format!("{}.jsonl", out.run_id)),
        "the base name must stay part 1"
    );

    // the reader reassembles the FULL ordered stream across parts
    let reader =
        WalReader::open(&state, bridge, &out.run_id).expect("the rotated WAL must open");
    assert!(!reader.truncated_tail());
    assert_eq!(reader.parts(), parts.len());
    let recs = reader
        .records()
        .expect("the rotated stream must scan cleanly");
    assert_eq!(recs.len(), LINES as usize);
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(
            r.seq,
            i as u64 + 1,
            "seq must stay contiguous across parts at record {i}"
        );
        assert_eq!(r.run_id, out.run_id);
        let expect = format!("rotation-drill-line-{i:06}-{}", "p".repeat(50));
        assert_eq!(r.raw, expect, "raws must match the source exactly at {i}");
    }

    // per-part size: ≤ cap + one record line of slack (pinned decision); every part
    // but the last reached the cap (rotation fires between records, never within one)
    for (i, (no, _path, size)) in parts.iter().enumerate() {
        assert!(
            *size <= CAP + 8192,
            "part {no} exceeds cap + one-line slack: {size}"
        );
        if i + 1 < parts.len() {
            assert!(*size >= CAP, "part {no} closed below the cap: {size}");
        }
    }
}

/// Numeric part-order drill (P2/T5 target 2): a run with 13 parts (base + `.2`…`.13`)
/// must read `.10` AFTER `.9` and AFTER `.2` — numeric order, never lexicographic.
/// Hand-crafted is safe here: the reader validates RECORD provenance (run_id match,
/// seq monotonicity) but not file provenance — every record below is a valid §6
/// line, so the drill exercises the reader's ORDER, not its leniency. A
/// lexicographic sort would read `.jsonl.10` (seq 91–100) between `.1` and `.2`
/// (seq 11–20) and trip the cross-part seq check; the full ordered-vector assertion
/// kills that regression independently of any writer-side pin.
#[test]
fn part_order_numeric_across_twelve_plus_parts() {
    let run = "wal-order-0123456789";
    let bridge = "wal-order";
    let (_tmp, state) = fresh("order", bridge);
    let dir = state.join("bridges").join(bridge).join("wal");

    // part k (k = 1 base, 2…13 numbered) carries seqs (k-1)*10+1 … k*10, each raw
    // encoding its own part number so a mis-order shows up in the DATA, not just
    // in the seq gate.
    let mut expected_seqs: Vec<u64> = Vec::new();
    for k in 1..=13u32 {
        let mut part = String::new();
        for j in 1..=10u64 {
            let seq = (k as u64 - 1) * 10 + j;
            expected_seqs.push(seq);
            part.push_str(&rec(run, seq, &format!("part-{k:02}-line-{j:02}")));
            part.push('\n');
        }
        let name = if k == 1 {
            format!("{run}.jsonl")
        } else {
            format!("{run}.jsonl.{k}")
        };
        std::fs::write(dir.join(name), part.as_bytes()).unwrap();
    }

    let reader = WalReader::open(&state, bridge, run).expect("13 valid parts must open");
    assert_eq!(reader.parts(), 13, "every numbered part must be discovered");
    let recs = reader
        .records()
        .expect("numeric part order must not trip the seq gate");
    let seqs: Vec<u64> = recs.iter().map(|r| r.seq).collect();
    assert_eq!(
        seqs, expected_seqs,
        "parts must read in NUMERIC order: .10 after .9 and after .2"
    );
    // the data agrees: record i carries the part encoded in its seq range
    for (i, r) in recs.iter().enumerate() {
        let k = (i as u64 / 10) + 1;
        assert!(
            r.raw.starts_with(&format!("part-{k:02}-")),
            "record {i} (seq {}) carries foreign part data: {}",
            r.seq,
            r.raw
        );
    }
}

/// Torn-tail POSITION matrix (P2/T5 target 3): the only damage a crash may leave
/// that the reader accepts is an unterminated final segment in the LAST part.
/// (a) torn mid-multibyte-UTF8 tail, (b) torn inside a nested JSON string with
/// escaped quotes, (c) empty (0-byte) LAST part, (d) empty single part (session
/// killed before the first record), (e) an empty FIRST part with content after —
/// writer-UNREACHABLE (rotation opens the next part and the crossing record is
/// written to it immediately; the only zero-byte window is open→first-write, which
/// leaves the NEW part newest), pinned here as reader-legal anyway: an empty part
/// is "no records, no tail", never an error.
#[test]
fn torn_tail_matrix_positions_and_empty_parts() {
    let run = "wal-matrix-0123456789";
    let bridge = "wal-matrix";

    // (a) torn mid-multibyte-UTF8: the tail ends on the LEAD byte 0xC3 of "ä"
    // (0xC3 0xA4) — the recovery must not mistake the dangling lead byte for a
    // record, and the byte count must be exact.
    let (_tmp, state) = fresh("matrix-a", bridge);
    let tail: &[u8] = b"{\"run_id\":\"x\",\"raw\":\"w\xc3";
    let mut bytes =
        format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).into_bytes();
    bytes.extend_from_slice(tail);
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let reader = WalReader::open(&state, bridge, run).expect("a torn tail must not error");
    assert!(reader.truncated_tail());
    assert_eq!(reader.truncated_tail_bytes(), tail.len() as u64);
    let recs = reader.records().expect("complete lines must scan cleanly");
    assert_eq!(recs.len(), 2);
    assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2]);

    // (b) torn INSIDE a nested JSON string carrying escaped quotes: the tail is
    // mid-string (`\"bye` cut after the backslash-escaped quote) — still only a
    // torn tail, still recovered-without-error.
    let (_tmp, state) = fresh("matrix-b", bridge);
    let tail: &[u8] = b"{\"run_id\":\"x\",\"raw\":\"he said \\\"bye";
    let mut bytes = format!("{}\n", rec(run, 1, "a")).into_bytes();
    bytes.extend_from_slice(tail);
    write_part(&state, bridge, &format!("{run}.jsonl"), &bytes);
    let reader = WalReader::open(&state, bridge, run).expect("a torn tail must not error");
    assert!(reader.truncated_tail());
    assert_eq!(reader.truncated_tail_bytes(), tail.len() as u64);
    let recs = reader.records().expect("complete lines must scan cleanly");
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].seq, 1);

    // (c) empty LAST part (0 bytes): legal — the rotation opened it, the crash
    // landed before the first write. Recovery = part 1's records, no tail flag.
    let (_tmp, state) = fresh("matrix-c", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).as_bytes(),
    );
    write_part(&state, bridge, &format!("{run}.jsonl.2"), b"");
    let reader = WalReader::open(&state, bridge, run).expect("an empty last part must open");
    assert_eq!(reader.parts(), 2);
    assert!(!reader.truncated_tail());
    assert_eq!(reader.truncated_tail_bytes(), 0);
    let recs = reader.records().expect("part 1 must scan cleanly");
    assert_eq!(recs.len(), 2);

    // (d) a single EMPTY part (session killed before the first record): zero
    // records, no tail, never an error and never NoParts (the part EXISTS).
    let (_tmp, state) = fresh("matrix-d", bridge);
    write_part(&state, bridge, &format!("{run}.jsonl"), b"");
    let reader = WalReader::open(&state, bridge, run).expect("an empty part must open");
    assert!(!reader.truncated_tail());
    assert!(reader.records().unwrap().is_empty());

    // (e) empty FIRST part + content after: writer-unreachable (see doc), but the
    // reader's rule is uniform — an empty part contributes no records and no tail.
    let (_tmp, state) = fresh("matrix-e", bridge);
    write_part(&state, bridge, &format!("{run}.jsonl"), b"");
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).as_bytes(),
    );
    let reader = WalReader::open(&state, bridge, run).expect("empty parts must open");
    assert!(!reader.truncated_tail());
    let recs = reader.records().expect("part 2 must scan cleanly");
    assert_eq!(recs.len(), 2);
}

/// Listing hygiene (P2/T5 target 4): garbage and part-SHAPE fakes must not enter
/// `runs()`, must not fool `latest()` via mtime, and a symlinked run-id file must
/// be skipped in the listing while `WalReader::open` refuses it LOUDLY (ELOOP via
/// O_NOFOLLOW — an attack marker must not masquerade as "no WAL here").
#[test]
fn listing_hygiene_garbage_fakes_and_symlinks() {
    let (_tmp, state) = fresh("hygiene", "wal-hygiene");
    let dir = state.join("bridges").join("wal-hygiene").join("wal");
    let run_a = "wal-hygiene-aaaaaaaaaa";
    let run_b = "wal-hygiene-bbbbbbbbbb";
    let run_c = "wal-hygiene-cccccccccc"; // fakes only — must never be offered
    let run_d = "wal-hygiene-dddddddddd"; // symlinked — loud refusal, never listed
    let run_e = "wal-hygiene-eeeeeeeeee"; // a DIRECTORY named like a part

    // real runs: A base only, B base + rotated part (B newest among REAL runs)
    std::fs::write(
        dir.join(format!("{run_a}.jsonl")),
        format!("{}\n", rec(run_a, 1, "a")).as_bytes(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(
        dir.join(format!("{run_b}.jsonl")),
        format!("{}\n", rec(run_b, 1, "a")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_b}.jsonl.2")),
        format!("{}\n", rec(run_b, 2, "b")).as_bytes(),
    )
    .unwrap();

    // garbage + part-shaped fakes — written LAST so their mtimes are the newest;
    // `latest()` must still not be fooled by them.
    std::fs::write(dir.join("README.md"), b"# not a wal\n").unwrap();
    std::fs::write(dir.join("notes.tmp"), b"scratch\n").unwrap();
    std::fs::write(dir.join(".hidden.tmp"), b"scratch\n").unwrap();
    std::fs::write(
        dir.join(format!("{run_a}.jsonl.01")), // leading zeros: not writer-minted
        format!("{}\n", rec(run_a, 2, "fake")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_a}.jsonl.0")), // 0 is not a part shape
        format!("{}\n", rec(run_a, 2, "fake")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_c}.jsonl.bak")), // wrong suffix entirely
        format!("{}\n", rec(run_c, 1, "fake")).as_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join(format!("{run_c}.jsonl.1")), // stray .1: never writer-minted
        format!("{}\n", rec(run_c, 1, "fake")).as_bytes(),
    )
    .unwrap();
    std::fs::create_dir(dir.join(format!("{run_e}.jsonl"))).unwrap(); // dir, not a file

    // symlinked run-id file → a victim OUTSIDE the wal dir
    let victim = state.join("victim.jsonl");
    std::fs::write(&victim, format!("{}\n", rec(run_d, 1, "victim")).as_bytes()).unwrap();
    std::os::unix::fs::symlink(&victim, dir.join(format!("{run_d}.jsonl"))).unwrap();

    // runs(): ONLY the real runs, sorted — fakes, dirs and the symlink never appear
    assert_eq!(
        runs(&state, "wal-hygiene"),
        vec![run_a.to_string(), run_b.to_string()],
        "runs() must list only real runs: garbage, .01/.0/.1/.bak fakes, dirs and symlinks are not runs"
    );

    // latest(): the fakes carry the NEWEST mtimes (written last) — latest() must
    // still pick the real run whose newest part was modified most recently (B).
    assert_eq!(
        latest(&state, "wal-hygiene").as_deref(),
        Some(run_b),
        "latest() must not be fooled by mtime-fresh fakes"
    );

    // the symlinked run: skipped in the listing (above), but opening it is LOUD —
    // the NOFOLLOW open refuses the symlink (ELOOP), never "no WAL here".
    let err = WalReader::open(&state, "wal-hygiene", run_d).unwrap_err();
    match err {
        WalError::Io { ref path, ref source } => {
            assert!(
                path.ends_with(format!("{run_d}.jsonl")),
                "the refusal must name the symlinked part: {err}"
            );
            assert_eq!(
                source.raw_os_error(),
                Some(libc::ELOOP),
                "the symlink refusal must be ELOOP: {err}"
            );
        }
        other => panic!("a symlinked run id must be refused LOUDLY, not as NoParts: {other}"),
    }
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        format!("{}\n", rec(run_d, 1, "victim")).as_bytes(),
        "the victim was read through the symlink!"
    );

    // a DIRECTORY named like a part: not a run, and opening it is NoParts (the
    // listing skips non-regular entries), never a panic.
    assert!(!runs(&state, "wal-hygiene").contains(&run_e.to_string()));
    let err = WalReader::open(&state, "wal-hygiene", run_e).unwrap_err();
    assert!(matches!(err, WalError::NoParts { .. }), "{err}");
}

/// Seq contract corners (P2/T5 target 5): same-seq multi-updates (`update_idx`
/// 0,1,2 — §6.1) keep their write order through the reader; a seq HOLE at a
/// rotation boundary (a refused write, T4 W4) is tolerated; and the first record
/// of part N+1 may carry a seq EQUAL to the last of part N (equal, never a
/// rewind).
#[test]
fn seq_contract_corners_updates_holes_and_boundaries() {
    let run = "wal-seq-0123456789";
    let bridge = "wal-seq";

    /// A record line carrying an explicit `update_idx` (the `rec` helper omits it
    /// when 0; the wire shape keeps it when non-zero).
    fn rec_u(run_id: &str, seq: u64, update_idx: u32, raw: &str) -> String {
        format!(
            r#"{{"run_id":"{run_id}","engine_id":"wal-test","config_rev":"deadbeefdeadbeef","definition_rev":"0123456789abcdef","seq":{seq},"update_idx":{update_idx},"ingest_ts":"2026-01-01T00:00:00.000Z","mono_ns":1,"kind":"line","ts_source":"ingest","level":"info","raw":"{raw}"}}"#
        )
    }

    // (a) same-seq multi-update WITHIN one part: update_idx 0,1,2 in write order —
    // the reader does not reorder them, and equal seqs are never a rewind.
    let (_tmp, state) = fresh("seq-a", bridge);
    let body = format!(
        "{}\n{}\n{}\n",
        rec_u(run, 5, 0, "u0"),
        rec_u(run, 5, 1, "u1"),
        rec_u(run, 5, 2, "u2")
    );
    write_part(&state, bridge, &format!("{run}.jsonl"), body.as_bytes());
    let recs = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .expect("same-seq updates must not error");
    let got: Vec<(u64, u32, String)> = recs
        .iter()
        .map(|r| (r.seq, r.update_idx, r.raw.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            (5, 0, "u0".to_string()),
            (5, 1, "u1".to_string()),
            (5, 2, "u2".to_string())
        ],
        "same-seq updates must keep their write order"
    );

    // (b) the SAME seq straddling a part boundary: part 1 ends on seq 7 idx 1,
    // part 2 opens on seq 7 idx 2 — equal across parts is legal (not a rewind).
    let (_tmp, state) = fresh("seq-b", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!(
            "{}\n{}\n",
            rec_u(run, 7, 0, "p1u0"),
            rec_u(run, 7, 1, "p1u1")
        )
        .as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec_u(run, 7, 2, "p2u2")).as_bytes(),
    );
    let recs = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .expect("an equal seq across the boundary must not error");
    assert_eq!(
        recs.iter().map(|r| (r.seq, r.update_idx)).collect::<Vec<_>>(),
        vec![(7, 0), (7, 1), (7, 2)]
    );

    // (c) a HOLE at the rotation boundary (W4 refused write, then rotate): seqs
    // 8 and 9 never landed — holes are tolerated, the stream continues at 10.
    let (_tmp, state) = fresh("seq-c", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n{}\n", rec(run, 6, "a"), rec(run, 7, "b")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n{}\n", rec(run, 10, "c"), rec(run, 11, "d")).as_bytes(),
    );
    let recs = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .expect("a seq hole must not error");
    assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![6, 7, 10, 11]);

    // (d) first record of part N+1 seq EQUAL to the last of part N (idx 0): the
    // boundary rule is "equal or greater", never a rewind.
    let (_tmp, state) = fresh("seq-d", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", rec(run, 10, "a")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec(run, 10, "b")).as_bytes(),
    );
    let recs = WalReader::open(&state, bridge, run)
        .unwrap()
        .records()
        .expect("an equal seq at the boundary must not error");
    assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![10, 10]);
}

#[test]
fn interior_empty_part_is_legal_and_records_survive() {
    // T5 review probe-1: strictly-interior 0-byte part (writer-unreachable but reader-legal
    // per the uniform rule at wal.rs) — a mutation rejecting ONLY interior empties must die.
    let (_tmp, state) = fresh("wal-mid-empty", "lt-b");
    let run = "run_mid";
    write_part(&state, "lt-b", "run_mid.jsonl", format!("{}\n", rec(run, 1, "a")).as_bytes());
    write_part(&state, "lt-b", "run_mid.jsonl.2", b"");
    write_part(
        &state,
        "lt-b",
        "run_mid.jsonl.3",
        format!("{}\n", rec(run, 2, "b")).as_bytes(),
    );
    let mut rd = WalReader::open(&state, "lt-b", run).expect("interior empty part is legal");
    // records() consumes the reader — snapshot the metadata first.
    let (parts, tail) = (rd.parts(), rd.truncated_tail());
    let recs = rd.records().unwrap();
    let raws: Vec<&str> = recs.iter().map(|r| r.raw.as_str()).collect();
    assert_eq!(raws, vec!["a", "b"]);
    assert_eq!(parts, 3);
    assert!(!tail);
}

#[test]
fn latest_picks_mtime_newest_not_lexicographic_greatest() {
    // T5 review nit: in the older test the lexicographic winner was ALSO mtime-newest,
    // so mtime was never separated from the tie-break. Here the newest run sorts FIRST.
    let (_tmp, state) = fresh("wal-latest-mtime", "lt-b");
    write_part(
        &state,
        "lt-b",
        "run_z.jsonl",
        format!("{}\n", rec("run_z", 1, "z")).as_bytes(),
    );
    write_part(
        &state,
        "lt-b",
        "run_a.jsonl",
        format!("{}\n", rec("run_a", 1, "a")).as_bytes(),
    );
    use std::fs::FileTimes;
    let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let wal = state.join("bridges/lt-b/wal");
    let fz = std::fs::OpenOptions::new().write(true).open(wal.join("run_z.jsonl")).unwrap();
    fz.set_times(FileTimes::new().set_modified(older)).unwrap();
    let fa = std::fs::OpenOptions::new().write(true).open(wal.join("run_a.jsonl")).unwrap();
    fa.set_times(FileTimes::new().set_modified(SystemTime::now())).unwrap();
    assert_eq!(
        latest(&state, "lt-b").as_deref(),
        Some("run_a"),
        "latest() must trust mtime over the lexicographic tie-break"
    );
}
