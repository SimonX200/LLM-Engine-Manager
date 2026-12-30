//! WAL replay driver surface (P2/T6): the §4.4 dedup contract
//! `(run_id, seq, update_idx)` — first-wins exact-key collapse, same-seq `\r`
//! updates as DISTINCT keys, same-key payload conflict as a hard error — plus
//! torn-tail/hole inheritance, cross-part/cross-run determinism, the refusal
//! gates, and a REAL one-shot session whose CR-update WAL must replay
//! byte-for-byte (the update_idx-sharing proof: a `(run_id, seq)`-only dedup
//! would collapse seq 1's three updates and die here).

use lem_bridge::test_fixtures::TempDir;
use lem_bridge::wal::{runs, WalError};
use lem_bridge::{replay, replay_runs, run_bridge, BridgePaths};
use lem_proto::{
    ApplyPolicy, Bundle, LaunchTemplate, LogRecord, ModelRef, Policy, RestartBackoff,
};
use std::path::{Path, PathBuf};

/// Minimal valid LogRecord JSON line (same shape as the `wal` harness).
fn rec(run_id: &str, seq: u64, raw: &str) -> String {
    format!(
        r#"{{"run_id":"{run_id}","engine_id":"replay-test","config_rev":"deadbeefdeadbeef","definition_rev":"0123456789abcdef","seq":{seq},"ingest_ts":"2026-01-01T00:00:00.000Z","mono_ns":1,"kind":"line","ts_source":"ingest","level":"info","raw":"{raw}"}}"#
    )
}

/// A record line with an explicit `update_idx` (the `rec` helper omits it when 0).
fn rec_u(run_id: &str, seq: u64, update_idx: u32, raw: &str) -> String {
    format!(
        r#"{{"run_id":"{run_id}","engine_id":"replay-test","config_rev":"deadbeefdeadbeef","definition_rev":"0123456789abcdef","seq":{seq},"update_idx":{update_idx},"ingest_ts":"2026-01-01T00:00:00.000Z","mono_ns":1,"kind":"line","ts_source":"ingest","level":"info","raw":"{raw}"}}"#
    )
}

/// A record line with an EXPLICIT ingest stamp — the double-write shape a retry
/// leaves behind: same key, same `raw`, fresh `ingest_ts`/`mono_ns`. First-wins
/// must keep the ORIGINAL stamp (last-wins would silently rewrite the timeline).
fn rec_ts(run_id: &str, seq: u64, raw: &str, ingest_ts: &str, mono_ns: u64) -> String {
    format!(
        r#"{{"run_id":"{run_id}","engine_id":"replay-test","config_rev":"deadbeefdeadbeef","definition_rev":"0123456789abcdef","seq":{seq},"ingest_ts":"{ingest_ts}","mono_ns":{mono_ns},"kind":"line","ts_source":"ingest","level":"info","raw":"{raw}"}}"#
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

/// Exact-key duplicates collapse FIRST-WINS, later ones drop — and the kept
/// record is the FIRST occurrence, observably so even when the double-write
/// carried a fresh ingest stamp (same key, same `raw`, different `mono_ns`).
/// Interleaving: a duplicate may only FOLLOW its original (a duplicate of an
/// earlier seq would be a seq rewind — the reader's gate, not dedup's business).
#[test]
fn duplicate_exact_records_collapse_first_wins() {
    let run = "replay-dupe-0123456789";
    let bridge = "replay-dupe";
    let (_tmp, state) = fresh("dupe-a", bridge);

    // (a) byte-identical duplicate lines: first-wins and last-wins are
    // observationally identical here (same bytes survive either way) — the
    // counter `dupes_dropped` is what pins the contract.
    let lines = [
        rec(run, 1, "alpha"),
        rec(run, 1, "alpha"), // exact dup of (1,0) — byte-identical
        rec(run, 2, "beta"),
        rec(run, 2, "beta"), // exact dup of (2,0)
        rec(run, 3, "gamma"),
    ];
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", lines.join("\n")).as_bytes(),
    );
    let r = replay(&state, bridge, run).expect("exact dupes must not error");
    assert_eq!(
        r.records().iter().map(|x| x.seq).collect::<Vec<_>>(),
        vec![1, 2, 3],
        "each key appears exactly once, in first-occurrence order"
    );
    assert_eq!(r.stats().records, 3);
    assert_eq!(r.stats().dupes_dropped, 2, "both later dupes dropped: {:?}", r.stats());
    assert!(!r.stats().torn_tail);
    assert_eq!(r.stats().parts, 1);

    // (b) the RETRY shape: same key, same `raw`, FRESH ingest stamp (a re-ingest
    // after a crash double-write). First-wins keeps the ORIGINAL stamp — this is
    // where first-wins is observable (a last-wins flip rewrites the timeline).
    let (_tmp2, state2) = fresh("dupe-b", bridge);
    let lines2 = [
        rec_ts(run, 1, "alpha", "2026-01-01T00:00:00.000Z", 1),
        rec_ts(run, 1, "alpha", "2026-01-01T00:00:09.999Z", 99), // retry: same key+raw, new stamp
        rec(run, 2, "beta"),
        rec_ts(run, 2, "beta", "2026-01-01T00:00:19.999Z", 199), // retry of (2,0)
        rec(run, 3, "gamma"),
    ];
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", lines2.join("\n")).as_bytes(),
    );
    let r2 = replay(&state2, bridge, run).unwrap();
    assert_eq!(r2.records().len(), 3);
    assert_eq!(r2.stats().dupes_dropped, 2);
    assert_eq!(
        r2.records()[0].mono_ns, 1,
        "first-wins: the FIRST ingest stamp is canonical, not the retry's"
    );
    assert_eq!(
        r2.records()[0].ingest_ts, "2026-01-01T00:00:00.000Z",
        "first-wins keeps the original timeline"
    );
    assert_eq!(r2.records()[1].mono_ns, 1, "the retry of (2,0) is dropped too");

    // (c) replay is idempotent: a second replay of the same bytes yields the
    // same records and the same counters.
    let r2b = replay(&state2, bridge, run).unwrap();
    assert_eq!(
        serde_json::to_string(r2.records()).unwrap(),
        serde_json::to_string(r2b.records()).unwrap(),
        "two invocations are byte-stable"
    );
    assert_eq!(r2.stats(), r2b.stats());
}

/// Same-seq `\r` updates (update_idx 0,1,2 — §6.1) are DISTINCT keys: all
/// survive dedup untouched, and a duplicate of ONE update collapses without
/// touching its siblings. A `(run_id, seq)`-only dedup drops idx 1 and 2 here
/// and is dead on arrival — this test is its kill shot.
#[test]
fn same_seq_updates_are_distinct_keys_and_all_survive() {
    let run = "replay-updates-0123456789";
    let bridge = "replay-updates";
    let (_tmp, state) = fresh("updates-a", bridge);

    // (a) the cr-progress shape: one physical line rewritten by CR yields
    // (5,0),(5,1),(5,2); the next line resets to (6,0).
    let lines = [
        rec_u(run, 5, 0, "u0"),
        rec_u(run, 5, 1, "u1"),
        rec_u(run, 5, 2, "u2"),
        rec_u(run, 6, 0, "next"),
    ];
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", lines.join("\n")).as_bytes(),
    );
    let r = replay(&state, bridge, run).unwrap();
    let got: Vec<(u64, u32, String)> = r
        .records()
        .iter()
        .map(|x| (x.seq, x.update_idx, x.raw.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            (5, 0, "u0".to_string()),
            (5, 1, "u1".to_string()),
            (5, 2, "u2".to_string()),
            (6, 0, "next".to_string())
        ],
        "all three same-seq updates are distinct keys and all survive"
    );
    assert_eq!(r.stats().dupes_dropped, 0, "distinct keys are NOT dupes");
    assert_eq!(r.stats().records, 4);

    // (b) a duplicate of ONE update (idx 1) collapses first-wins WITHOUT
    // touching its siblings — the key includes update_idx, not just seq.
    let (_tmp2, state2) = fresh("updates-b", bridge);
    let lines2 = [
        rec_u(run, 5, 0, "u0"),
        rec_u(run, 5, 1, "u1"),
        rec_u(run, 5, 1, "u1"), // exact dup of (5,1) only
        rec_u(run, 5, 2, "u2"),
    ];
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", lines2.join("\n")).as_bytes(),
    );
    let r2 = replay(&state2, bridge, run).unwrap();
    assert_eq!(
        r2.records()
            .iter()
            .map(|x| (x.seq, x.update_idx))
            .collect::<Vec<_>>(),
        vec![(5, 0), (5, 1), (5, 2)],
        "the dup of (5,1) drops; (5,0) and (5,2) are untouched"
    );
    assert_eq!(r2.stats().dupes_dropped, 1);
}

/// Same key, DIFFERENT `raw` payload: provenance says one key = one line, so
/// this is a [`WalError::DedupConflict`] hard error naming seq/update_idx and
/// both raws (display-truncated) — the replay ends there, never guessing which
/// write is canonical.
#[test]
fn same_key_different_payload_is_a_hard_error() {
    let run = "replay-conflict-0123456789";
    let bridge = "replay-conflict";

    // (a) the conflict itself: (1,0) "first" then (1,0) "SECOND".
    let (_tmp, state) = fresh("conflict-a", bridge);
    let body = format!(
        "{}\n{}\n{}\n",
        rec(run, 1, "first"),
        rec(run, 1, "SECOND"), // same key (1,0), different raw
        rec(run, 2, "third"),
    );
    write_part(&state, bridge, &format!("{run}.jsonl"), body.as_bytes());
    let err = replay(&state, bridge, run).unwrap_err();
    match &err {
        WalError::DedupConflict {
            seq,
            update_idx,
            first_raw,
            second_raw,
        } => {
            assert_eq!(*seq, 1);
            assert_eq!(*update_idx, 0);
            assert_eq!(first_raw, "first");
            assert_eq!(second_raw, "SECOND");
        }
        other => panic!("same-key payload conflict must be a DedupConflict: {other}"),
    }
    let msg = err.to_string();
    assert!(
        msg.contains("seq 1") && msg.contains("update_idx 0"),
        "the error names the coordinates: {msg}"
    );

    // (b) the truncation bound: a pathological payload cannot bloat the error.
    let (_tmp2, state2) = fresh("conflict-b", bridge);
    let long = "x".repeat(5_000);
    let body2 = format!(
        "{}\n{}\n",
        rec(run, 1, "first"),
        rec(run, 1, &long),
    );
    write_part(&state2, bridge, &format!("{run}.jsonl"), body2.as_bytes());
    let err2 = replay(&state2, bridge, run).unwrap_err();
    match &err2 {
        WalError::DedupConflict {
            second_raw, ..
        } => {
            assert!(
                second_raw.len() < long.len(),
                "the second raw must be display-truncated: {} bytes",
                second_raw.len()
            );
            assert!(second_raw.contains("truncated"), "marker present: {second_raw}");
        }
        other => panic!("expected DedupConflict: {other}"),
    }
    assert!(err2.to_string().len() < 1_000, "the message stays bounded");

    // (c) NOT a conflict: same seq, DIFFERENT update_idx, different raws —
    // distinct keys (§6.1), both survive.
    let (_tmp3, state3) = fresh("conflict-c", bridge);
    let body3 = format!(
        "{}\n{}\n",
        rec_u(run, 7, 0, "a"),
        rec_u(run, 7, 1, "b"),
    );
    write_part(&state3, bridge, &format!("{run}.jsonl"), body3.as_bytes());
    let r3 = replay(&state3, bridge, run).unwrap();
    assert_eq!(r3.records().len(), 2);
    assert_eq!(r3.stats().dupes_dropped, 0);

    // (d) the conflict is found ACROSS parts too: part 1 ends on (9,0) "x",
    // part 2 re-writes (9,0) with "y" — dedup does not stop at the rotation.
    let (_tmp4, state4) = fresh("conflict-d", bridge);
    write_part(
        &state4,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n{}\n", rec(run, 8, "p1"), rec(run, 9, "x")).as_bytes(),
    );
    write_part(
        &state4,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec(run, 9, "y")).as_bytes(),
    );
    let err4 = replay(&state4, bridge, run).unwrap_err();
    assert!(
        matches!(err4, WalError::DedupConflict { seq: 9, update_idx: 0, .. }),
        "cross-part same-key conflict: {err4}"
    );
}

/// Torn tail + seq holes are INHERITED from the reader and pass through dedup
/// untouched: complete lines before the tail survive, holes are not filled,
/// stats carry the tail facts. A torn tail OUTSIDE the last part stays the
/// hard error the reader pins.
#[test]
fn replay_survives_torn_tail_and_holes() {
    let run = "replay-torn-0123456789";
    let bridge = "replay-torn";
    let (_tmp, state) = fresh("torn-a", bridge);

    // part 1: seq 1,2 then a HOLE (3,4 refused by W4) — part 2 continues at 5
    // with two same-seq updates, then a crash torn tail mid-line.
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).as_bytes(),
    );
    let tail = b"{\"seq\":6,\"raw\":\"partial";
    let mut p2 = format!(
        "{}\n{}\n",
        rec_u(run, 5, 0, "e"),
        rec_u(run, 5, 1, "f")
    )
    .into_bytes();
    p2.extend_from_slice(tail);
    write_part(&state, bridge, &format!("{run}.jsonl.2"), &p2);

    let r = replay(&state, bridge, run).expect("a torn tail must not error");
    assert_eq!(
        r.records()
            .iter()
            .map(|x| (x.seq, x.update_idx))
            .collect::<Vec<_>>(),
        vec![(1, 0), (2, 0), (5, 0), (5, 1)],
        "complete lines survive; the hole is tolerated, never filled"
    );
    let st = r.stats();
    assert_eq!(st.records, 4);
    assert_eq!(st.dupes_dropped, 0);
    assert_eq!(st.parts, 2);
    assert!(st.torn_tail, "the planted tail must be flagged");
    assert_eq!(st.truncated_tail_bytes, tail.len() as u64);

    // a second replay is byte-stable (idempotence under a torn tail).
    let r2 = replay(&state, bridge, run).unwrap();
    assert_eq!(
        serde_json::to_string(r.records()).unwrap(),
        serde_json::to_string(r2.records()).unwrap()
    );
    assert_eq!(st, r2.stats());

    // a torn tail in a part that is NOT the last stays corruption (inherited).
    let (_tmp2, state2) = fresh("torn-b", bridge);
    let mut p1 = format!("{}\n", rec(run, 1, "a")).into_bytes();
    p1.extend_from_slice(tail);
    write_part(&state2, bridge, &format!("{run}.jsonl"), &p1);
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec(run, 2, "b")).as_bytes(),
    );
    let err = replay(&state2, bridge, run).unwrap_err();
    assert!(
        matches!(err, WalError::CorruptLine { part: 1, .. }),
        "a torn tail outside the last part must be a hard error: {err}"
    );
}

/// ≥3 parts + 2 runs through [`replay_runs`]: parts reassemble in NUMERIC order
/// (base, .2, .10 — not lexicographic), the output order is the CALLER's slice
/// order (filesystem order is not chronology), cross-run same-seq is legal, and
/// two invocations are byte-stable (replay idempotence).
#[test]
fn replay_across_parts_and_runs_deterministic() {
    let run_a = "replay-parts-aaaaaaaaaa";
    let run_b = "replay-parts-bbbbbbbbbb";
    let bridge = "replay-parts";
    let (_tmp, state) = fresh("parts-a", bridge);

    // run A: FOUR parts — .10 proves numeric ordering (.2 before .10).
    write_part(
        &state,
        bridge,
        &format!("{run_a}.jsonl"),
        format!("{}\n{}\n", rec(run_a, 1, "a1"), rec(run_a, 2, "a2")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run_a}.jsonl.2"),
        format!("{}\n{}\n", rec(run_a, 3, "a3"), rec_u(run_a, 4, 0, "a4")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run_a}.jsonl.3"),
        format!("{}\n", rec_u(run_a, 4, 1, "a5")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run_a}.jsonl.10"),
        format!("{}\n", rec(run_a, 5, "a6")).as_bytes(),
    );
    // run B: ONE part, seqs OVERLAPPING run A's (1..3) — cross-run same-seq is
    // legal (§6.2: seq is per-run); the two replays never share a key space.
    write_part(
        &state,
        bridge,
        &format!("{run_b}.jsonl"),
        format!("{}\n{}\n{}\n", rec(run_b, 1, "b1"), rec(run_b, 2, "b2"), rec(run_b, 3, "b3"))
            .as_bytes(),
    );
    assert_eq!(
        runs(&state, bridge),
        vec![run_a.to_string(), run_b.to_string()],
        "listing hygiene (sorted) — precondition for the ordering assertions"
    );

    // caller's slice order [A, B]: A first, then B — regardless of the listing.
    let ids = vec![run_a.to_string(), run_b.to_string()];
    let out: Vec<lem_bridge::Replay> = replay_runs(&state, bridge, &ids)
        .map(|r| r.expect("both runs replay cleanly"))
        .collect();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].run_id(), run_a);
    assert_eq!(out[1].run_id(), run_b);
    assert_eq!(
        out[0].records()
            .iter()
            .map(|x| (x.seq, x.update_idx, x.raw.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (1, 0, "a1"),
            (2, 0, "a2"),
            (3, 0, "a3"),
            (4, 0, "a4"),
            (4, 1, "a5"),
            (5, 0, "a6")
        ],
        "parts reassemble base → .2 → .3 → .10 (numeric, not lexicographic)"
    );
    assert_eq!(
        out[1].records()
            .iter()
            .map(|x| (x.seq, x.raw.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "b1"), (2, "b2"), (3, "b3")],
        "run B's seq 1..3 are its OWN keys, untouched by run A"
    );
    assert_eq!(out[0].stats().parts, 4);
    assert_eq!(out[1].stats().parts, 1);
    assert_eq!(out[0].stats().dupes_dropped, 0);
    assert_eq!(out[0].stats().records, 6);

    // REVERSED slice order [B, A]: output follows the SLICE, not the filesystem
    // (this is the mutation kill-shot for "order = filesystem order").
    let ids_rev = vec![run_b.to_string(), run_a.to_string()];
    let out_rev: Vec<lem_bridge::Replay> = replay_runs(&state, bridge, &ids_rev)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(out_rev[0].run_id(), run_b);
    assert_eq!(out_rev[1].run_id(), run_a);

    // byte-stability: a second invocation serializes identical records.
    let ser = |v: &[lem_bridge::Replay]| {
        v.iter()
            .map(|r| serde_json::to_string(r.records()).unwrap())
            .collect::<Vec<_>>()
            .join("|")
    };
    assert_eq!(ser(&out), ser(&out));
    let out2: Vec<lem_bridge::Replay> = replay_runs(&state, bridge, &ids)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(ser(&out), ser(&out2), "two invocations are byte-stable");
    for (a, b) in out.iter().zip(&out2) {
        assert_eq!(a.stats(), b.stats());
    }

    // an empty slice yields nothing (no runs, no errors).
    assert!(replay_runs(&state, bridge, &[]).next().is_none());
}

/// The refusal gates: traversal/relative run ids and bad bridge names are
/// refused BEFORE any path is built; an unknown run is `NoParts`; a symlinked
/// part-shaped name is refused LOUDLY (ELOOP), never followed to a victim; and
/// [`replay_runs`] attributes each error to exactly its position.
#[test]
fn replay_refuses_traversal_symlinks_and_missing() {
    let run = "replay-gates-0123456789";
    let bridge = "replay-gates";
    let (_tmp, state) = fresh("gates-a", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", rec(run, 1, "ok")).as_bytes(),
    );

    // traversal / relative / NUL run ids: Refused, nothing touched.
    for bad in ["", ".", "..", "../escape", "a/b", "x\0y"] {
        let err = replay(&state, bridge, bad).unwrap_err();
        assert!(
            matches!(err, WalError::Refused(_)),
            "run id {bad:?} must be refused before any path is built: {err}"
        );
    }
    // bad bridge names (§4.5 slug rules): Refused.
    for bad_bridge in ["", "x", "BAD NAME", "-lead", "a b"] {
        let err = replay(&state, bad_bridge, run).unwrap_err();
        assert!(
            matches!(err, WalError::Refused(_)),
            "bridge {bad_bridge:?} must be refused: {err}"
        );
    }
    // unknown run: NoParts, never an empty success.
    let err = replay(&state, bridge, "replay-gates-zzzzzzzzzz").unwrap_err();
    assert!(matches!(err, WalError::NoParts { .. }), "{err}");

    // a symlinked part-shaped name stays in the part set and is refused LOUDLY
    // (ELOOP) — never silently "no WAL here", never followed to the victim.
    let (_tmp2, state2) = fresh("gates-b", bridge);
    let victim = _tmp2.path().join("victim.jsonl");
    std::fs::write(&victim, format!("{}\n", rec(run, 1, "victim-bytes"))).unwrap();
    std::os::unix::fs::symlink(&victim, state2.join("bridges").join(bridge).join("wal").join(format!("{run}.jsonl"))).unwrap();
    let err = replay(&state2, bridge, run).unwrap_err();
    match err {
        WalError::Io { ref path, .. } => assert!(
            path.ends_with(format!("{run}.jsonl")),
            "the refusal must name the symlinked part: {err}"
        ),
        other => panic!("a symlinked WAL part must be refused with an IO error: {other}"),
    }
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        format!("{}\n", rec(run, 1, "victim-bytes")),
        "the victim file is untouched"
    );

    // replay_runs attributes errors per position: [bad, good] → Refused then Ok;
    // [good, missing] → Ok then NoParts.
    let ids = vec![
        "..".to_string(),
        run.to_string(),
    ];
    let results: Vec<_> = replay_runs(&state, bridge, &ids).collect();
    match &results[0] {
        Err(WalError::Refused(_)) => {}
        other => panic!("expected Refused at position 0, got {other:?}"),
    }
    assert!(
        results[1].is_ok(),
        "the good run after the bad id still replays"
    );
    let ids2 = vec![run.to_string(), "replay-gates-zzzzzzzzzz".to_string()];
    let results2: Vec<_> = replay_runs(&state, bridge, &ids2).collect();
    assert!(results2[0].is_ok());
    assert!(matches!(results2[1], Err(WalError::NoParts { .. })));
}

/// REAL session identity drill (one-shot `run_bridge`): the CR-progress shape
/// the session mints — one physical line rewritten by `\r` into seq 1 with
/// update_idx 0,1,2 plus seq 2 — must replay UNTOUCHED: replayed records ==
/// the physical WAL lines byte-for-byte, every update_idx kept, zero dupes.
/// A `(run_id, seq)`-only dedup collapses seq 1's three updates and dies here;
/// this is the same proof against the real writer, not just hand-crafted lines.
#[test]
fn real_session_cr_updates_replay_untouched() {
    let tmp = TempDir::new("cr-replay");
    let state_root = tmp.path().join("state");
    let b = Bundle {
        bridge: "replay-cr".into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "deadbeefdeadbeef".into(),
        launch: LaunchTemplate {
            exe: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf 'load: 1%%\\rload: 2%%\\rload: 3%%\\nnext line\\n'".into(),
            ],
            cwd: "/".into(),
            env_file: None,
            user: None,
            ulimits: vec![],
            pid_match: None,
        },
        schema: serde_json::json!({"args": [], "env": [], "request": []}),
        desired: serde_json::json!({"bridge": "replay-cr", "env": {}}),
        extraction_spec: "".into(),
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
        expected_rendered: serde_json::json!({
            "exe": "/bin/sh",
            "args": [
                "-c",
                "printf 'load: 1%%\\rload: 2%%\\rload: 3%%\\nnext line\\n'"
            ],
            "cwd": "/",
            "env": {},
        }),
        grant: None,
    };
    let paths = BridgePaths { state_root: state_root.clone() };
    let o = run_bridge(&b, &paths, None).expect("the one-shot session must run");

    // the physical WAL is the ground truth
    let wal_file = paths.wal("replay-cr").join(format!("{}.jsonl", o.run_id));
    let wal_txt = std::fs::read_to_string(&wal_file).expect("the session wrote a WAL");
    let physical: Vec<LogRecord> = wal_txt
        .lines()
        .map(|l| serde_json::from_str(l).expect("every WAL line is a valid record"))
        .collect();
    assert_eq!(physical.len(), 4, "3 CR updates on line 1 + the next line");
    assert_eq!(
        physical.iter().map(|r| r.seq).collect::<Vec<_>>(),
        vec![1, 1, 1, 2]
    );
    assert_eq!(
        physical
            .iter()
            .map(|r| r.update_idx)
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 0],
        "the real writer mints the §6.1 update_idx shape"
    );

    // replay == physical, untouched: every record survives, in order, byte-equal
    let r = replay(&state_root, "replay-cr", &o.run_id).expect("replay the real run");
    assert_eq!(
        serde_json::to_string(r.records()).unwrap(),
        serde_json::to_string(&physical).unwrap(),
        "the replayed stream IS the physical WAL content"
    );
    assert_eq!(
        r.records()
            .iter()
            .map(|x| (x.seq, x.update_idx))
            .collect::<Vec<_>>(),
        vec![(1, 0), (1, 1), (1, 2), (2, 0)],
        "all three same-seq updates survive dedup untouched"
    );
    let st = r.stats();
    assert_eq!(st.records, 4);
    assert_eq!(st.dupes_dropped, 0, "the real writer never double-writes");
    assert_eq!(st.parts, 1);
    assert!(!st.torn_tail);
    assert_eq!(st.truncated_tail_bytes, 0);

    // and the listing agrees: the run is the bridge's only run
    assert_eq!(runs(&state_root, "replay-cr"), vec![o.run_id.clone()]);
}