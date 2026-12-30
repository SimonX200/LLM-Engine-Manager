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
// ---------------------------------------------------------------- P2/T6 adversarial wave
//
// Targets 1-7 of the T6 replay-driver adversarial edge pass: the eager-drain memory
// boundary (no cap exists — REVIEWER CANDIDATE for T8), DedupConflict preview bounds
// at multibyte/empty/control edges, cross-part conflict error shape, update_idx as a
// pure KEY component (holes/non-monotonicity accepted), replay_runs error attribution
// + true laziness, the live-session race under an eager drain, and degenerate part
// sets (empty / torn-tail-only).

/// A record line whose `raw` is embedded via `serde_json` escaping — the preview
/// drills need payloads the `rec` helper's raw interpolation cannot carry (control
/// chars, quotes): the line stays valid JSON while `raw` carries arbitrary bytes
/// (NUL excepted — the reader refuses that one layer down, wal harness territory).
fn rec_raw(run_id: &str, seq: u64, update_idx: u32, raw: &str) -> String {
    let raw_json = serde_json::to_string(raw).unwrap();
    format!(
        r#"{{"run_id":"{run_id}","engine_id":"replay-test","config_rev":"deadbeefdeadbeef","definition_rev":"0123456789abcdef","seq":{seq},"update_idx":{update_idx},"ingest_ts":"2026-01-01T00:00:00.000Z","mono_ns":1,"kind":"line","ts_source":"ingest","level":"info","raw":{raw_json}}}"#
    )
}

/// Poll `f` until it yields `Some` or `secs` elapse (the live-drill wait helper —
/// the supervisor harness's `wait_until` equivalent, local to this binary).
fn wait_some<T>(secs: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// P2/T6 adversarial wave — TARGET 1 (MEMORY BOUNDARY): the eager-drain pin at a
/// moderate-but-real size. A 4-part ≈200 MiB synthetic WAL (164,443 records, 1 KiB
/// raw each; measured in the T6 adversarial wave: 2.9 s drain, VmHWM ≈ 425 MiB
/// ≈ 2.1× WAL — printed by every run below) replays cleanly: stats exact,
/// stream-wide seq integrity, raw spot integrity.
///
/// ## REVIEWER CANDIDATE — replay() has NO size guard (T8 transport design gap)
///
/// Read from the code, not from a hostile input:
/// - `replay(state_dir, bridge, run_id)` takes NO policy/limit parameter — there is
///   nothing a caller could use to cap it;
/// - the module's only bound constant is `RAW_PREVIEW_MAX` (error DISPLAY only);
/// - `WalReader::open` / `list_part_files` impose no part-count or byte cap;
/// - §6's `max_log_bytes` bounds ONE PART writer-side (rotation), and the policy
///   ceiling `PolicyLimits::max_max_log_bytes` is 64 GiB PER PART — the part COUNT
///   is unbounded, so a run's total is unbounded.
///
/// Consequence: peak memory ≈ 2× WAL bytes (the `records` Vec owns each `raw`, and
/// the dedup `HashMap` clones every `raw` a second time) + per-entry overhead. A
/// hostile multi-GB WAL drained eagerly is an OOM vector for T8's reconnect path.
/// This test pins CURRENT behavior (success at 200 MiB); it deliberately does NOT
/// stress to multi-GB (an OOM drill endangers the machine — the gap is proven from
/// the code above). Disposition: REVIEWER CANDIDATE for T8 (add a replay budget or
/// a lazy entry point), NOT a current-code bug: the module docs' "the WAL is
/// bounded" claim is about the session's OWN output and holds for self-produced
/// WALs only.
#[test]
fn replay_200mib_synthetic_wal_eager_drain_no_policy_cap() {
    let run = "replay-big-0123456789";
    let bridge = "replay-big";
    let (_tmp, state) = fresh("big-a", bridge);
    let wal_dir = state.join("bridges").join(bridge).join("wal");

    // 4 parts × ≥50 MiB ≈ 200 MiB total; raw = 6 seq digits + 1018 'x' = 1024
    // bytes, so every record's raw STARTS with its own seq — a stream integrity
    // probe that costs nothing.
    let part_target = 50 * 1024 * 1024;
    let mut seq = 1u64;
    let started = std::time::Instant::now();
    for no in 1..=4u32 {
        let mut buf: Vec<u8> = Vec::with_capacity(part_target);
        while buf.len() < part_target {
            let raw = format!("{:06}{}", seq, "x".repeat(1018));
            buf.extend_from_slice(format!("{}\n", rec(run, seq, &raw)).as_bytes());
            seq += 1;
        }
        let file = if no == 1 {
            format!("{run}.jsonl")
        } else {
            format!("{run}.jsonl.{no}")
        };
        std::fs::write(wal_dir.join(file), &buf).unwrap();
    }
    let total = seq - 1;
    assert!(total > 150_000, "the drill must be substantial: {total} records");

    let r = replay(&state, bridge, run).expect("a 200 MiB WAL must replay cleanly");
    let st = r.stats();
    assert_eq!(st.records, total as usize);
    assert_eq!(st.dupes_dropped, 0);
    assert_eq!(st.parts, 4);
    assert!(!st.torn_tail);
    assert_eq!(st.truncated_tail_bytes, 0);
    assert_eq!(r.len(), total as usize);

    // stream-wide integrity: seq contiguous from 1; raw spot-checks (first, last,
    // every 4096th) carry their seq stamp and the full 1024 bytes.
    let recs = r.records();
    for (i, rec) in recs.iter().enumerate() {
        assert_eq!(rec.seq, i as u64 + 1, "seq contiguous from 1 at record {i}");
    }
    for i in recs.iter().enumerate().step_by(4096) {
        assert!(
            i.1.raw.starts_with(&format!("{:06}", i.0 as u64 + 1)),
            "record {}: raw lost its seq stamp",
            i.0
        );
        assert_eq!(i.1.raw.len(), 1024);
    }
    assert_eq!(recs.last().unwrap().seq, total);

    // OBSERVATION ONLY (never asserted — VmHWM is process-wide and parallel tests
    // share it): the memory cost of the eager drain, for the T8 budget decision.
    let hwm = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .map(str::to_string)
        });
    eprintln!(
        "replay 200 MiB / {total} records in {:?}; VmHWM (process-wide, incl. parallel tests): {} kB",
        started.elapsed(),
        hwm.as_deref().unwrap_or("n/a (non-linux)")
    );
}

/// P2/T6 adversarial wave — TARGET 2 (preview bounds): `RAW_PREVIEW_MAX` truncation
/// is char-boundary SAFE and exact at the edges the existing 5000-ASCII drill cannot
/// reach: 3-byte chars straddling byte 160 (walk-back), 4-byte chars landing EXACTLY
/// on 160 (no walk-back), len == 160 pass-through, 161/163 boundaries, empty raws on
/// both sides, control chars. No panic at any boundary; the error Display stays
/// bounded. (NUL raws are the READER's CorruptLine gate, not preview territory.)
#[test]
fn dedup_conflict_preview_multibyte_and_control_bounds() {
    let run = "replay-preview-0123456789";
    let bridge = "replay-preview";

    // one-part WAL whose (1,0) key carries `first` then `second` → conflict.
    let conflict = |first: &str, second: &str| {
        let (_tmp, state) = fresh("preview", bridge);
        write_part(
            &state,
            bridge,
            &format!("{run}.jsonl"),
            format!(
                "{}\n{}\n",
                rec_raw(run, 1, 0, first),
                rec_raw(run, 1, 0, second)
            )
            .as_bytes(),
        );
        replay(&state, bridge, run).unwrap_err()
    };

    // (a) 3-byte chars (U+20AC '€'): 300 × 3 = 900 bytes. Byte 160 falls MID-char
    // (160 = 3·53 + 1) → walk-back to 159; prefix = 53 '€'; marker counts the rest.
    let err = conflict(&"€".repeat(300), &"y".repeat(300));
    match &err {
        WalError::DedupConflict {
            seq,
            update_idx,
            first_raw,
            second_raw,
        } => {
            assert_eq!((*seq, *update_idx), (1, 0));
            assert_eq!(
                first_raw,
                &format!("{}…(+741 bytes truncated)", "€".repeat(53)),
                "3-byte walk-back: 900 bytes → 159-byte payload + marker"
            );
            let payload = first_raw.split('…').next().unwrap();
            assert_eq!(payload.len(), 159, "payload bound: walk-back lands on a char boundary");
            assert_eq!(
                second_raw,
                &format!("{}…(+140 bytes truncated)", "y".repeat(160)),
                "ASCII side truncates at exactly 160"
            );
        }
        other => panic!("expected DedupConflict: {other}"),
    }
    assert!(err.to_string().len() < 1_000, "the message stays bounded");

    // (b) 4-byte chars (U+1F600): 300 × 4 = 1200 bytes; 160 = 4·40 lands EXACTLY
    // on a boundary → no walk-back; prefix = 40 emoji; marker +1040.
    let err = conflict(&"😀".repeat(300), "x");
    match &err {
        WalError::DedupConflict { first_raw, .. } => {
            assert_eq!(
                first_raw,
                &format!("{}…(+1040 bytes truncated)", "😀".repeat(40)),
                "exact-boundary 4-byte case: no walk-back needed"
            );
        }
        other => panic!("expected DedupConflict: {other}"),
    }

    // (c) len == 160 EXACTLY (53 '€' + 'x'): pass-through, NO marker, bytes exact.
    let exact160 = format!("{}x", "€".repeat(53)); // 159 + 1 = 160 bytes
    assert_eq!(exact160.len(), 160);
    let err = conflict(&exact160, "other");
    match &err {
        WalError::DedupConflict { first_raw, .. } => {
            assert_eq!(first_raw, &exact160, "len == RAW_PREVIEW_MAX is NOT truncated");
            assert!(!first_raw.contains("truncated"));
        }
        other => panic!("expected DedupConflict: {other}"),
    }

    // (d) 161 bytes (53 '€' + "xy"): byte 160 IS a boundary → prefix 160, +1 marker.
    let err = conflict(&format!("{}xy", "€".repeat(53)), "z");
    match &err {
        WalError::DedupConflict { first_raw, .. } => {
            assert_eq!(
                first_raw,
                &format!("{}x…(+1 bytes truncated)", "€".repeat(53))
            );
        }
        other => panic!("expected DedupConflict: {other}"),
    }

    // (e) 163 bytes (54 '€' + 'z'): byte 160 mid-char → walk-back to 159, +4.
    let err = conflict(&format!("{}z", "€".repeat(54)), "z2");
    match &err {
        WalError::DedupConflict { first_raw, .. } => {
            assert_eq!(
                first_raw,
                &format!("{}…(+4 bytes truncated)", "€".repeat(53))
            );
        }
        other => panic!("expected DedupConflict: {other}"),
    }

    // (f) empty raws on both sides: no panic, empty preview is the empty string.
    let err = conflict("", "x");
    match &err {
        WalError::DedupConflict { first_raw, second_raw, .. } => {
            assert_eq!(first_raw, "", "empty first raw previews as empty");
            assert_eq!(second_raw, "x");
        }
        other => panic!("expected DedupConflict: {other}"),
    }
    let err = conflict("y", "");
    match &err {
        WalError::DedupConflict { first_raw, second_raw, .. } => {
            assert_eq!(first_raw, "y");
            assert_eq!(second_raw, "");
        }
        other => panic!("expected DedupConflict: {other}"),
    }

    // (g) control chars (NUL excluded — reader gate): short passes through verbatim;
    // a 200-byte control run truncates at exactly 160 (all-ASCII → boundary exact).
    let ctrl_short = "\u{1}\u{2}\u{1b}[0m\u{7f}";
    let err = conflict(ctrl_short, "\u{1}\u{2}\u{1b}[1m\u{7f}");
    match &err {
        WalError::DedupConflict { first_raw, second_raw, .. } => {
            assert_eq!(first_raw, ctrl_short);
            assert_eq!(second_raw, "\u{1}\u{2}\u{1b}[1m\u{7f}");
        }
        other => panic!("expected DedupConflict: {other}"),
    }
    let long_ctrl: String = (0..200)
        .map(|i| ["\u{1}", "\u{2}", "\u{1b}", "\u{7f}", "A"][i % 5].chars().next().unwrap())
        .collect();
    assert_eq!(long_ctrl.len(), 200);
    let err = conflict(&long_ctrl, "x");
    match &err {
        WalError::DedupConflict { first_raw, .. } => {
            let expected_prefix: String = (0..160)
                .map(|i| ["\u{1}", "\u{2}", "\u{1b}", "\u{7f}", "A"][i % 5].chars().next().unwrap())
                .collect();
            assert_eq!(first_raw, &format!("{expected_prefix}…(+40 bytes truncated)"));
        }
        other => panic!("expected DedupConflict: {other}"),
    }
}

/// P2/T6 adversarial wave — TARGET 3 (cross-part conflict coordinates): a dup key
/// split part N / part N+1 (and across THREE parts) raises DedupConflict naming the
/// LOGICAL key (seq, update_idx) — the variant carries EXACTLY four fields (seq,
/// update_idx, first_raw, second_raw): NO part/line coordinates, unlike the reader's
/// CorruptLine/Integrity. Pinned here because T8's transport may want physical
/// positions — REVIEWER NOTE, not a behavior change. Also pinned: BOTH sides are
/// preview-truncated (the single-part drill only pinned the second), and a
/// cross-part EXACT dupe still collapses first-wins with the original ingest stamp.
#[test]
fn cross_part_conflict_error_shape_has_no_part_coordinates() {
    let run = "replay-xpart-0123456789";
    let bridge = "replay-xpart";

    // (a) (9,2) first in part 1, payload-differs in part 2.
    let (_tmp, state) = fresh("xpart-a", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n{}\n", rec(run, 8, "p1"), rec_u(run, 9, 2, "first-payload")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec_u(run, 9, 2, "SECOND-payload")).as_bytes(),
    );
    let err = replay(&state, bridge, run).unwrap_err();
    // exhaustive: the variant carries EXACTLY these four fields — no part/line.
    match &err {
        WalError::DedupConflict {
            seq,
            update_idx,
            first_raw,
            second_raw,
        } => {
            assert_eq!((*seq, *update_idx), (9, 2));
            assert_eq!(first_raw, "first-payload");
            assert_eq!(second_raw, "SECOND-payload");
        }
        other => panic!("cross-part payload conflict must be DedupConflict: {other}"),
    }
    let msg = err.to_string();
    assert!(
        msg.contains("seq 9") && msg.contains("update_idx 2"),
        "the error names the LOGICAL coordinates: {msg}"
    );
    assert!(
        !msg.contains("(part"),
        "the error must NOT claim a part position — the variant has none: {msg}"
    );

    // (b) BOTH sides truncated: part 1 carries a 5000-byte first payload, part 2 a
    // short different one — first_raw is previewed TOO (the existing drill only
    // pinned second_raw).
    let (_tmp2, state2) = fresh("xpart-b", bridge);
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", rec_raw(run, 10, 0, &"f".repeat(5000))).as_bytes(),
    );
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec_raw(run, 10, 0, "short")).as_bytes(),
    );
    let err = replay(&state2, bridge, run).unwrap_err();
    match &err {
        WalError::DedupConflict {
            first_raw, second_raw, ..
        } => {
            assert_eq!(
                first_raw,
                &format!("{}…(+4840 bytes truncated)", "f".repeat(160)),
                "the FIRST side is previewed too"
            );
            assert_eq!(second_raw, "short", "the short side passes verbatim");
        }
        other => panic!("expected DedupConflict: {other}"),
    }

    // (c) conflict across THREE parts: part 2 carries a DISTINCT key at the same
    // seq (legal, survives) — the conflict is part 1 vs part 3. seq never rewinds
    // (equal seq across parts is legal).
    let (_tmp3, state3) = fresh("xpart-c", bridge);
    write_part(
        &state3,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", rec_u(run, 11, 0, "A")).as_bytes(),
    );
    write_part(
        &state3,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec_u(run, 11, 1, "m")).as_bytes(),
    );
    write_part(
        &state3,
        bridge,
        &format!("{run}.jsonl.3"),
        format!("{}\n", rec_u(run, 11, 0, "B")).as_bytes(),
    );
    let err = replay(&state3, bridge, run).unwrap_err();
    assert!(
        matches!(
            &err,
            WalError::DedupConflict {
                seq: 11,
                update_idx: 0,
                first_raw,
                second_raw
            } if first_raw == "A" && second_raw == "B"
        ),
        "three-part conflict: {err}"
    );

    // (d) cross-part EXACT dupe collapses FIRST-WINS with stamp observability:
    // part 2 re-writes (12,0) with the same raw but a fresh ingest stamp — the
    // kept record carries part 1's ORIGINAL stamp, dupe counted.
    let (_tmp4, state4) = fresh("xpart-d", bridge);
    write_part(
        &state4,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", rec_ts(run, 12, "same", "2026-01-01T00:00:00.000Z", 100)).as_bytes(),
    );
    write_part(
        &state4,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec_ts(run, 12, "same", "2026-06-06T00:00:00.000Z", 999)).as_bytes(),
    );
    let r = replay(&state4, bridge, run).expect("an exact cross-part dupe is not a conflict");
    assert_eq!(r.len(), 1);
    assert_eq!(r.stats().dupes_dropped, 1);
    assert_eq!(r.records()[0].mono_ns, 100, "first-wins keeps the ORIGINAL stamp");
    assert_eq!(r.records()[0].ingest_ts, "2026-01-01T00:00:00.000Z");
}

/// P2/T6 adversarial wave — TARGET 4 (update_idx is a KEY component, not a counter):
/// holes within one seq are legal, non-monotonic update_idx under one seq is
/// ACCEPTED (the reader enforces seq monotonicity ONLY — `rec.seq < last_seq` is the
/// rewind gate), exact dupes collapse first-wins, u32::MAX rides through (no cap).
/// Stream order = FILE order; dedup never renumbers, never fills, never sorts.
#[test]
fn update_idx_holes_dupes_and_non_monotonic_under_seq() {
    let run = "replay-uidx-0123456789";
    let bridge = "replay-uidx";
    let (_tmp, state) = fresh("uidx-a", bridge);
    write_part(
        &state,
        bridge,
        &format!("{run}.jsonl"),
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            rec_u(run, 5, 0, "hole-start"), // (5,0)
            rec_u(run, 5, 2, "hole-end"),   // (5,2): (5,1) never came — legal hole
            rec_u(run, 6, 0, "dupe-a"),     // (6,0) first
            rec_u(run, 6, 0, "dupe-a"),     // exact dupe → dropped
            rec_u(run, 7, 0, "nm-0"),       // (7,0)
            rec_u(run, 7, 2, "nm-2"),       // (7,2) BEFORE (7,1) — non-monotonic
            rec_u(run, 7, 1, "nm-1"),       // arrives last — still accepted, file order
            rec_u(run, 8, u32::MAX, "max-idx"), // u32::MAX: no cap on update_idx
            rec_u(run, 8, 0, "zero-after-max"), // non-monotonic again, distinct key
        )
        .as_bytes(),
    );
    let r = replay(&state, bridge, run).unwrap();
    let keys: Vec<_> = r
        .records()
        .iter()
        .map(|x| (x.seq, x.update_idx))
        .collect();
    assert_eq!(
        keys,
        vec![
            (5, 0),
            (5, 2),
            (6, 0),
            (7, 0),
            (7, 2),
            (7, 1),
            (8, u32::MAX),
            (8, 0)
        ],
        "file order IS stream order; update_idx order is never enforced"
    );
    let st = r.stats();
    assert_eq!(st.records, 8);
    assert_eq!(st.dupes_dropped, 1, "only the (6,0) exact dupe dropped");
    // raws ride with their keys:
    assert_eq!(r.records()[0].raw, "hole-start");
    assert_eq!(r.records()[4].raw, "nm-2");
    assert_eq!(r.records()[5].raw, "nm-1");
    assert_eq!(r.records()[6].raw, "max-idx");
    assert_eq!(r.records()[7].raw, "zero-after-max");

    // cross-part: equal seq across the rotation with an update_idx hole
    // (9,0)→(9,2) — legal (the reader's seq gate allows EQUAL seq across parts).
    let (_tmp2, state2) = fresh("uidx-b", bridge);
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl"),
        format!("{}\n", rec_u(run, 9, 0, "x")).as_bytes(),
    );
    write_part(
        &state2,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n", rec_u(run, 9, 2, "z")).as_bytes(),
    );
    let r2 = replay(&state2, bridge, run).unwrap();
    assert_eq!(
        r2.records()
            .iter()
            .map(|x| (x.seq, x.update_idx, x.raw.as_str()))
            .collect::<Vec<_>>(),
        vec![(9, 0, "x"), (9, 2, "z")],
        "the hole survives the rotation untouched"
    );
    assert_eq!(r2.stats().parts, 2);
}

/// P2/T6 adversarial wave — TARGET 5 (replay_runs attribution, the mixes the
/// existing [bad,good]/[good,missing] drills do not reach): a MID-FILE corruption
/// at position 1 (CorruptLine, not an open failure), a DedupConflict at position 1,
/// an OPEN-TIME failure (torn tail outside the last part) at position 1, the
/// iterator CONTINUING past an error (position 2 still replays — no short-circuit),
/// and true LAZINESS: destroying run 1's part AFTER position 0 was yielded surfaces
/// its error at position 1 — an eager-collect implementation would have read run 1
/// up front and returned Ok here.
#[test]
fn replay_runs_error_attribution_mid_file_and_laziness() {
    let bridge = "replay-attr";
    let good0 = "replay-attr-aaaaaaaaaa";
    let bad_mid = "replay-attr-bbbbbbbbbb";
    let good2 = "replay-attr-cccccccccc";
    let (_tmp, state) = fresh("attr-a", bridge);
    let wal_dir = state.join("bridges").join(bridge).join("wal");
    write_part(
        &state,
        bridge,
        &format!("{good0}.jsonl"),
        format!("{}\n{}\n", rec(good0, 1, "g0a"), rec(good0, 2, "g0b")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{bad_mid}.jsonl"),
        format!("{}\nnot-a-record\n", rec(bad_mid, 1, "ok")).as_bytes(),
    );
    write_part(
        &state,
        bridge,
        &format!("{good2}.jsonl"),
        format!("{}\n", rec(good2, 1, "g2")).as_bytes(),
    );

    // (a) mid-file corruption at position 1; position 2 STILL replays.
    let ids = vec![
        good0.to_string(),
        bad_mid.to_string(),
        good2.to_string(),
    ];
    let results: Vec<_> = replay_runs(&state, bridge, &ids).collect();
    assert!(results[0].is_ok());
    match &results[1] {
        Err(WalError::CorruptLine { part, line, .. }) => {
            assert_eq!(
                (*part, *line),
                (1, 2),
                "the corrupt line is run 1's physical line 2"
            );
        }
        other => panic!("mid-file corruption must surface at position 1: {other:?}"),
    }
    let r2 = results[2]
        .as_ref()
        .expect("position 2 replays even after position 1 failed");
    assert_eq!(
        r2.run_id(),
        good2,
        "the iterator does NOT short-circuit on error"
    );

    // (b) DedupConflict at position 1 (replay-level error, attributed like any other).
    let conflict_run = "replay-attr-dddddddddd";
    write_part(
        &state,
        bridge,
        &format!("{conflict_run}.jsonl"),
        format!(
            "{}\n{}\n",
            rec_u(conflict_run, 1, 0, "a"),
            rec_u(conflict_run, 1, 0, "b")
        )
        .as_bytes(),
    );
    let ids = vec![good0.to_string(), conflict_run.to_string()];
    let results: Vec<_> = replay_runs(&state, bridge, &ids).collect();
    assert!(results[0].is_ok());
    assert!(
        matches!(
            &results[1],
            Err(WalError::DedupConflict {
                seq: 1,
                update_idx: 0,
                ..
            })
        ),
        "the conflict is attributed to position 1: {:?}",
        results[1]
    );

    // (c) OPEN-TIME failure at position 1: torn tail OUTSIDE the last part — the
    // error surfaces when the iterator reaches position 1, with the reader's
    // open-gate coordinates.
    let torn_run = "replay-attr-eeeeeeeeee";
    let mut p1 = format!("{}\n", rec(torn_run, 1, "x")).into_bytes();
    p1.extend_from_slice(b"{\"seq\":2"); // no newline: torn tail in a NON-last part
    std::fs::write(wal_dir.join(format!("{torn_run}.jsonl")), &p1).unwrap();
    write_part(
        &state,
        bridge,
        &format!("{torn_run}.jsonl.2"),
        format!("{}\n", rec(torn_run, 3, "y")).as_bytes(),
    );
    let ids = vec![good0.to_string(), torn_run.to_string()];
    let results: Vec<_> = replay_runs(&state, bridge, &ids).collect();
    assert!(results[0].is_ok());
    match &results[1] {
        Err(WalError::CorruptLine { part, line, reason }) => {
            assert_eq!((*part, *line), (1, 0), "open-gate coordinates");
            assert!(
                reason.contains("line boundary"),
                "the reason names the torn-tail-outside-last gate: {reason}"
            );
        }
        other => panic!("the open-time failure must surface at position 1: {other:?}"),
    }

    // (d) LAZINESS: consume position 0, THEN destroy run 1's part, then consume
    // position 1 → NoParts attributed to run 1. An eager-collect implementation
    // would have opened run 1 up front (while its part still existed) and returned
    // Ok — this pin kills that mutation.
    let lazy_run = "replay-attr-ffffffffff";
    write_part(
        &state,
        bridge,
        &format!("{lazy_run}.jsonl"),
        format!("{}\n", rec(lazy_run, 1, "l1")).as_bytes(),
    );
    let ids = vec![good0.to_string(), lazy_run.to_string()];
    let mut it = replay_runs(&state, bridge, &ids);
    assert!(it.next().unwrap().is_ok(), "position 0 is fine pre-sabotage");
    std::fs::remove_file(wal_dir.join(format!("{lazy_run}.jsonl"))).unwrap();
    match it.next().expect("position 1 still yields") {
        Err(WalError::NoParts { run_id }) => assert_eq!(run_id, lazy_run),
        other => panic!(
            "the lazy open must fail at position 1 with NoParts; an eager impl would say Ok: {other:?}"
        ),
    }
}

/// P2/T6 adversarial wave — TARGET 6 (live-vs-replay race under dedup): a REAL
/// session (`run_bridge` — the same prepare/run session machinery the supervisor
/// drives, in-process) streams 300 lines while replay() drains the GROWING WAL
/// eagerly mid-flight. Pinned (T5 lesson: a regular-file read converges on a
/// consistent PREFIX — append-only, unbuffered writer):
/// - mid-session replay NEVER Errs on growth (a torn tail at the read instant is
///   flagged, not fatal);
/// - stats.parts == the part count at open (1 — no rotation at the 64 MiB cap);
/// - the mid-session records are EXACTLY the final stream's prefix (byte-equal
///   LogRecords — the append-only invariant);
/// - after termination, final replay count == outcome.records (WAL-persisted).
/// RACE-WINDOW CHOICE (documented): the mid-session snapshot is asserted against
/// the post-termination re-open as a PREFIX (exact), plus a tolerant lower bound
/// (≥30 lines had landed) — NOT an exact count at open: between the "≥40 lines"
/// trigger and the reader's EOF the writer keeps appending, so the snapshot size
/// is legitimately "complete lines at the reader's EOF instant". A strict
/// final > mid inequality is NOT asserted: under extreme load the drain could land
/// after the last write — still a valid prefix. The torn-tail flag at the mid
/// instant is legal true OR false (writer mid-`write()` at EOF) — not asserted,
/// same freedom as the T5 live-reader drill.
#[test]
fn live_session_mid_replay_prefix_semantics() {
    let tmp = TempDir::new("live-replay");
    let state_root = tmp.path().join("state");
    let bridge = "replay-live";
    // 300 lines × 20 ms ≈ 6 s stream; heartbeat 300 s → no gap markers, seq 1..300.
    let script = "i=0; while [ $i -lt 300 ]; do echo live-replay-line-$i; sleep 0.02; i=$((i+1)); done";
    let b = Bundle {
        bridge: bridge.into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "deadbeefdeadbeef".into(),
        launch: LaunchTemplate {
            exe: "/bin/sh".into(),
            args: vec!["-c".into(), script.clone().into()],
            cwd: "/".into(),
            env_file: None,
            user: None,
            ulimits: vec![],
            pid_match: None,
        },
        schema: serde_json::json!({"args": [], "env": [], "request": []}),
        desired: serde_json::json!({"bridge": bridge, "env": {}}),
        extraction_spec: "".into(),
        model: ModelRef {
            name: "test".into(),
            sha256: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
            path: None,
        },
        policy: Policy {
            start_delay_s: 0.0,
            heartbeat_s: 300.0,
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
            "args": ["-c", script.clone()],
            "cwd": "/",
            "env": {},
        }),
        grant: None,
    };
    // map_err to String: `R<T>`'s `Box<dyn Error>` is not `Send`, so the raw
    // Result cannot cross the thread boundary (the closure's RETURN must be Send).
    let state_for_thread = state_root.clone();
    let handle = std::thread::spawn(move || {
        run_bridge(&b, &BridgePaths { state_root: state_for_thread }, None)
            .map_err(|e| e.to_string())
    });

    // wait for the live run id to appear (the WAL part is created at session start).
    let run = wait_some(30, || runs(&state_root, bridge).into_iter().next())
        .expect("the live session never produced a run id");
    assert_eq!(runs(&state_root, bridge), vec![run.clone()], "exactly one live run");

    // wait until ≥40 complete lines have landed, THEN drain mid-stream.
    let wal_dir = state_root.join("bridges").join(bridge).join("wal");
    wait_some(30, || {
        std::fs::read(wal_dir.join(format!("{run}.jsonl")))
            .ok()
            .map(|bytes| bytes.iter().filter(|&&c| c == b'\n').count())
            .filter(|&n| n >= 40)
    })
    .expect("the live WAL never grew past 40 lines");

    let mid = replay(&state_root, bridge, &run)
        .expect("a mid-session eager drain of a GROWING WAL must never Err");
    assert_eq!(
        mid.stats().parts, 1,
        "no rotation at the 64 MiB cap: parts == parts at open"
    );
    assert!(
        mid.len() >= 30,
        "the snapshot should hold a streamed prefix, got {}",
        mid.len()
    );
    for (i, rec) in mid.records().iter().enumerate() {
        assert_eq!(rec.seq, i as u64 + 1, "mid-session seq contiguous from 1 at {i}");
        assert_eq!(rec.run_id, run);
    }

    // let the session finish, then compare against the complete stream.
    let outcome = handle
        .join()
        .expect("the session thread panicked")
        .expect("the one-shot session must succeed");
    let final_r = replay(&state_root, bridge, &run).expect("post-stop replay");
    assert!(
        !final_r.stats().torn_tail,
        "a clean close leaves every line complete"
    );
    assert_eq!(
        final_r.stats().records as u64,
        outcome.records,
        "final replay == WAL-persisted count"
    );
    assert!(
        final_r.len() >= mid.len(),
        "the run grew (or the drain landed at the end — documented race window)"
    );
    assert_eq!(
        &final_r.records()[..mid.len()],
        mid.records(),
        "the mid-session snapshot is EXACTLY the final stream's prefix"
    );
}

/// P2/T6 adversarial wave — TARGET 7 (degenerate part sets): a ZERO-LENGTH part is
/// legal (empty file: no records, no tail — the reader's open gate passes it, never
/// NoParts); a part holding ONLY a torn tail replays as Ok with 0 records (the tail
/// is dropped before any parse — never CorruptLine) with the tail facts exact in
/// stats; an empty base part followed by a record part keeps both facts; a part
/// holding ONLY a blank newline is CORRUPTION (a complete line that is not a
/// record — the reader's gate, inherited by replay).
#[test]
fn empty_parts_and_torn_tail_only_parts_replay() {
    let run = "replay-empty-0123456789";
    let bridge = "replay-empty";

    // (a) zero-length part: Ok, 0 records, no tail — the full stats struct pinned.
    let (_tmp, state) = fresh("empty-a", bridge);
    write_part(&state, bridge, &format!("{run}.jsonl"), b"");
    let r = replay(&state, bridge, run).expect("an empty part is legal, never NoParts");
    assert!(r.is_empty());
    assert_eq!(
        r.stats(),
        lem_bridge::ReplayStats {
            records: 0,
            dupes_dropped: 0,
            parts: 1,
            torn_tail: false,
            truncated_tail_bytes: 0,
        }
    );

    // (b) torn tail ONLY (no complete line): Ok, 0 records, tail facts exact. The
    // tail is dropped BEFORE any parse — it never becomes a CorruptLine.
    let (_tmp2, state2) = fresh("empty-b", bridge);
    let tail = format!("{{\"run_id\":\"{run}\",\"seq\":1,\"raw\":\"half-written");
    write_part(&state2, bridge, &format!("{run}.jsonl"), tail.as_bytes()); // no trailing \n
    let r2 = replay(&state2, bridge, run).expect("a torn tail is never an error");
    assert!(r2.is_empty());
    assert_eq!(
        r2.stats(),
        lem_bridge::ReplayStats {
            records: 0,
            dupes_dropped: 0,
            parts: 1,
            torn_tail: true,
            truncated_tail_bytes: tail.len() as u64,
        }
    );

    // (c) empty base part + records in .2: parts == 2, records from part 2, no tail.
    let (_tmp3, state3) = fresh("empty-c", bridge);
    write_part(&state3, bridge, &format!("{run}.jsonl"), b"");
    write_part(
        &state3,
        bridge,
        &format!("{run}.jsonl.2"),
        format!("{}\n{}\n", rec(run, 1, "a"), rec(run, 2, "b")).as_bytes(),
    );
    let r3 = replay(&state3, bridge, run).unwrap();
    assert_eq!(r3.len(), 2);
    assert_eq!(r3.stats().parts, 2);
    assert!(!r3.stats().torn_tail);
    assert_eq!(r3.stats().truncated_tail_bytes, 0);

    // (d) blank line ONLY: a COMPLETE line that is not a record → CorruptLine
    // (part 1, line 1) — the writer never mints blank lines; the reader treats
    // every newline-terminated line as a record-or-corruption.
    let (_tmp4, state4) = fresh("empty-d", bridge);
    write_part(&state4, bridge, &format!("{run}.jsonl"), b"\n");
    let err = replay(&state4, bridge, run).unwrap_err();
    assert!(
        matches!(err, WalError::CorruptLine { part: 1, line: 1, .. }),
        "a blank line is corruption, not an empty success: {err}"
    );
}
