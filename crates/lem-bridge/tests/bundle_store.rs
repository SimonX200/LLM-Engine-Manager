//! §4.4 bundle persistence — integration tests moved verbatim out of `src/bundle_store.rs`'s
//! inline `mod tests` (T4c). They use only the public persistence surface + shared fixtures,
//! so they live in the crate's `tests/` directory (cargo-test harness `bundle_store`).

use lem_bridge::bundle_store::{
    apply_bundle, bundle_path, bundle_prev_path, load_bundle, persist_bundle, BUNDLE_FILE,
    DEGRADED_MARKER,
};
use lem_bridge::test_fixtures::{valid_bundle, TempDir};
use lem_bridge::validate::{validate_bundle, PolicyLimits};
use lem_bridge::{run_bridge, BridgePaths};
use lem_proto::Bundle;
use std::path::PathBuf;

fn bundle_for(name: &str) -> Bundle {
    let mut b = valid_bundle();
    b.bridge = name.into();
    b
}

fn state_for(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let state = tmp.path().join("state");
    (tmp, state)
}

#[test]
fn roundtrip_returns_equal_bundle_and_not_degraded() {
    let (_tmp, state) = state_for("bstore-rt");
    assert!(!state.join(".git").exists(), "bundle-state is never a git repo (§4.7)");
    let b = bundle_for("rt");
    persist_bundle(&state, &b).unwrap();
    assert!(!state.join(".git").exists(), "persist must never git-init bridge-state");
    // first persist creates NO backup (§4.4 single-level prev)
    assert!(
        !bundle_prev_path(&state, "rt").exists(),
        "first persist must not create bundle.prev.json"
    );
    let loaded = load_bundle(&state, "rt").unwrap().expect("persisted bundle must load");
    assert!(!loaded.degraded);
    assert_eq!(loaded.degraded_marker(), None);
    assert_eq!(loaded.bundle, b);
    assert_eq!(loaded.bundle.content_sha256(), b.content_sha256());
    // private state modes (review minor 19)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fmode = std::fs::metadata(bundle_path(&state, "rt")).unwrap().permissions().mode();
        assert_eq!(fmode & 0o777, 0o600, "bundle.json must be 0600, got {fmode:#o}");
        let dmode = std::fs::metadata(state.join("bridges/rt")).unwrap().permissions().mode();
        assert_eq!(dmode & 0o777, 0o700, "bridge state dir must be 0700, got {dmode:#o}");
    }
}

#[test]
fn persist_over_corrupt_current_keeps_the_good_backup() {
    // review W2: corrupt canonical must never clobber the only valid backup.
    let (_tmp, state) = state_for("bstore-clobber");
    let b1 = bundle_for("clobber");
    persist_bundle(&state, &b1).unwrap();
    let mut b2 = b1.clone();
    b2.config_rev = "2222333344445555".into();
    persist_bundle(&state, &b2).unwrap(); // prev := b1 (valid)
    let good_prev_bytes = std::fs::read(bundle_prev_path(&state, "clobber")).unwrap();

    std::fs::write(bundle_path(&state, "clobber"), b"{\"broken\": trunca").unwrap();
    let mut b3 = b1.clone();
    b3.config_rev = "6666777788889999".into();
    persist_bundle(&state, &b3).unwrap();

    assert_eq!(
        std::fs::read(bundle_prev_path(&state, "clobber")).unwrap(),
        good_prev_bytes,
        "prev must still be the last GOOD bundle (b1), not the corrupt current"
    );
    let loaded = load_bundle(&state, "clobber").unwrap().unwrap();
    assert!(!loaded.degraded);
    assert_eq!(loaded.bundle, b3);
}

#[test]
fn tampered_bundle_fails_self_hash_check() {
    // review M5: hand-editing a field without the envelope sha must be detected on load.
    let (_tmp, state) = state_for("bstore-tamper");
    let b = bundle_for("tamper");
    persist_bundle(&state, &b).unwrap();
    let path = bundle_path(&state, "tamper");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    v["config_rev"] = serde_json::json!("deadbeefdeadbeef");
    std::fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let e = load_bundle(&state, "tamper").unwrap_err().to_string();
    assert!(e.contains("bundle_sha_mismatch"), "tamper must be a hash mismatch: {e}");
}

#[test]
fn file_under_wrong_bridge_name_is_refused() {
    // review B3: bridges/<a>/bundle.json describing bridge "b" must never load as "a".
    let (_tmp, state) = state_for("bstore-mismatch");
    let b = bundle_for("mmm-real");
    persist_bundle(&state, &b).unwrap();
    let src = bundle_path(&state, "mmm-real");
    let dst_dir = state.join("bridges").join("mmm-other");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::copy(&src, dst_dir.join(BUNDLE_FILE)).unwrap();
    let e = load_bundle(&state, "mmm-other").unwrap_err().to_string();
    assert!(e.contains("bundle.bridge mismatch"), "identity guard must fire: {e}");
}

#[test]
fn persist_rejects_unvalidatable_bridge_name() {
    let (_tmp, state) = state_for("bstore-badslug");
    let mut b = bundle_for("ok-name");
    b.bridge = "../evil".into();
    let e = persist_bundle(&state, &b).unwrap_err().to_string();
    assert!(e.contains("bad bridge name"), "path traversal via name must fail: {e}");
    assert!(!state.join("bridges").join("..").exists());
    // nothing may be created at all when the name is rejected up front
    assert!(
        !state.join("bridges").exists()
            || std::fs::read_dir(state.join("bridges")).unwrap().next().is_none(),
        "nothing may be created for a rejected name"
    );
}

#[test]
fn rotation_prev_is_byte_equal_to_previous_bundle_including_sha() {
    let (_tmp, state) = state_for("bstore-rot");
    let b1 = bundle_for("rot");
    persist_bundle(&state, &b1).unwrap();
    let first_bytes = std::fs::read(bundle_path(&state, "rot")).unwrap();
    let sha1 = b1.content_sha256();

    let mut b2 = b1.clone();
    b2.config_rev = "cafebabe00000001".into();
    b2.definition_rev = "0011223344556677".into();
    persist_bundle(&state, &b2).unwrap();
    let cur_bytes = std::fs::read(bundle_path(&state, "rot")).unwrap();
    assert_ne!(cur_bytes, first_bytes, "second bundle must change the canonical bytes");
    let prev_bytes = std::fs::read(bundle_prev_path(&state, "rot")).unwrap();
    assert_eq!(
        prev_bytes, first_bytes,
        "bundle.prev.json must be byte-identical to the previous bundle.json"
    );
    let prev_parsed: Bundle = serde_json::from_slice(&prev_bytes).unwrap();
    assert_eq!(prev_parsed, b1);
    assert_eq!(
        prev_parsed.content_sha256(),
        sha1,
        "rotated backup must parse back to the previous bundle sha"
    );
    let cur_loaded = load_bundle(&state, "rot").unwrap().unwrap();
    assert_eq!(cur_loaded.bundle, b2);
    assert_eq!(cur_loaded.bundle.content_sha256(), b2.content_sha256());
}

#[test]
fn corrupted_current_with_valid_prev_returns_degraded_bundle() {
    let (_tmp, state) = state_for("bstore-degraded");
    let b1 = bundle_for("degraded");
    persist_bundle(&state, &b1).unwrap();
    let mut b2 = b1.clone();
    b2.config_rev = "1111222233334444".into();
    persist_bundle(&state, &b2).unwrap();

    // simulate a truncated/half-written canonical file (the pre-atomicity failure shape)
    std::fs::write(bundle_path(&state, "degraded"), b"{\"bridge\": \"trunc").unwrap();
    let loaded = load_bundle(&state, "degraded")
        .unwrap()
        .expect("fallback to bundle.prev.json must yield Some");
    assert!(loaded.degraded, "must report degraded fallback");
    assert_eq!(loaded.degraded_marker(), Some(DEGRADED_MARKER));
    assert_eq!(loaded.degraded_marker(), Some("degraded: using previous bundle"));
    assert_eq!(loaded.bundle, b1, "degraded bundle is the previous copy (b1)");
    assert_eq!(loaded.bundle.content_sha256(), b1.content_sha256());
}

#[test]
fn both_current_and_prev_corrupt_return_distinct_err() {
    let (_tmp, state) = state_for("bstore-both");
    let b1 = bundle_for("both");
    persist_bundle(&state, &b1).unwrap();
    let mut b2 = b1.clone();
    b2.config_rev = "aaaabbbbccccdddd".into();
    persist_bundle(&state, &b2).unwrap();

    std::fs::write(bundle_path(&state, "both"), b"not json").unwrap();
    std::fs::write(bundle_prev_path(&state, "both"), b"also not json").unwrap();
    let e = load_bundle(&state, "both").unwrap_err().to_string();
    assert!(
        e.contains("bundle.json corrupt") && e.contains("bundle.prev.json also corrupt"),
        "both-corrupt Err must name both copies: {e}"
    );

    // corrupt current + absent prev is also Err, never None
    std::fs::remove_file(bundle_prev_path(&state, "both")).unwrap();
    let e = load_bundle(&state, "both").unwrap_err().to_string();
    assert!(
        e.contains("bundle.json corrupt") && e.contains("bundle.prev.json absent"),
        "corrupt current without backup must be Err, not None: {e}"
    );
}

/// T4 hardening (envelope pair): `persist_bundle` is the RAW writer — the documented
/// exception that bypasses §4.4 validation (tests + boot-gate drills only). `apply_bundle`
/// is the ONE authoritative door (validate → persist). The pair pin: the SAME invalid input
/// the raw writer accepts must be refused by `apply_bundle` — and the refusal must write
/// NOTHING (validation runs before the atomic writer, so the canonical bytes stay as the
/// raw-persisted copy).
#[test]
fn apply_bundle_refuses_what_persist_bundle_accepts() {
    let (_tmp, state) = state_for("bstore-pair");
    let mut bad = valid_bundle();
    bad.bridge = "pair".into();
    bad.model.name = String::new(); // §4.4 model.name_empty — validation-negative only

    // sanity: the gate refuses this input ...
    assert!(
        validate_bundle(&bad, PolicyLimits::default()).is_err(),
        "the fixture must be validation-negative for this pair test to mean anything"
    );
    // ... and the RAW writer accepts it (bypasses validation — documented exception)
    persist_bundle(&state, &bad).unwrap();
    let loaded = load_bundle(&state, "pair")
        .unwrap()
        .expect("the raw-persisted bundle must load (sha-consistent)");
    assert_eq!(loaded.bundle.model.name, "");

    // the authoritative writer refuses the SAME input ...
    let e = apply_bundle(&state, &bad, PolicyLimits::default())
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("bundle rejected by validation"),
        "apply_bundle must name the §4.4 gate: {e}"
    );
    // ... and the refusal wrote NOTHING: the canonical file still holds the raw bytes
    let bytes = std::fs::read(bundle_path(&state, "pair")).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        v["model"]["name"],
        serde_json::json!(""),
        "a refused apply_bundle must not have written"
    );

    // positive pair: a VALID bundle applies through the same door (and rotates prev)
    let mut ok = valid_bundle();
    ok.bridge = "pair".into();
    apply_bundle(&state, &ok, PolicyLimits::default()).unwrap();
    let loaded2 = load_bundle(&state, "pair").unwrap().unwrap();
    assert_eq!(loaded2.bundle.model.name, "unit-model");
    assert!(
        bundle_prev_path(&state, "pair").exists(),
        "the applied bundle must rotate the previous (raw-persisted) copy to prev"
    );
}

/// T4 hardening (component-guard scope pin): the round-2 MAJOR-3 guard covers `bridges`
/// and `bridges/<name>` ONLY. The per-bridge `wal/` dir is created LATER by persist_bundle
/// (`create_dir_all`) and is NOT component-checked: a `wal` symlink planted before persist
/// is FOLLOWED, and a session's WAL writes land in the symlink target — OUTSIDE the state
/// root. This test PINS THAT ACTUAL BEHAVIOR (a passing pin, not an aspiration); the gap
/// is flagged for review in the T4 hardening report (the 0700 dir modes mitigate, they do
/// not eliminate it — same threat class the bridges/<name> guard closes).
#[test]
fn wal_component_symlink_guard_refuses_planted_wal_symlink() {
    // T4 tester pinned the GAP; T4 review closed it: the component guard now covers
    // bridges/<name>/wal too — planted symlink must be REFUSED, victim untouched.
    #[cfg(unix)]
    {
        let (_tmp, state) = state_for("bstore-walsym");
        let victim = {
            let v = state.parent().unwrap().join("victim-wal");
            std::fs::create_dir_all(&v).unwrap();
            v
        };
        std::fs::create_dir_all(state.join("bridges/wsym")).unwrap();
        std::os::unix::fs::symlink(&victim, state.join("bridges/wsym/wal")).unwrap();
        let mut b = bundle_for("wsym");
        b.bridge = "wsym".into();
        b.desired["bridge"] = serde_json::json!("wsym");
        let e = persist_bundle(&state, &b).unwrap_err().to_string();
        assert!(e.contains("not a real directory"), "wal symlink must be refused: {e}");
        assert!(
            std::fs::read_dir(&victim).unwrap().next().is_none(),
            "victim WAL dir must stay untouched"
        );
        // and a legitimate (absent-or-real) wal dir still persists fine
        std::fs::remove_file(state.join("bridges/wsym/wal")).unwrap();
        persist_bundle(&state, &b).unwrap();
        assert!(state.join("bridges/wsym/wal").is_dir());
    }
}

#[test]
fn symlinked_state_directories_are_refused() {
    // round-2 MAJOR-3: `bridges/<name>` or `bridges` as symlinks would redirect every
    // write/chmod outside the state root — the component guard refuses before any IO.
    #[cfg(unix)]
    {
        let (_tmp, state) = state_for("bstore-dirsym");
        let victim = {
            let v = state.parent().unwrap().join("victim-dir");
            std::fs::create_dir_all(&v).unwrap();
            v
        };
        std::fs::create_dir_all(state.join("bridges")).unwrap();
        std::os::unix::fs::symlink(&victim, state.join("bridges/symname")).unwrap();
        let e = persist_bundle(&state, &bundle_for("symname")).unwrap_err().to_string();
        assert!(e.contains("not a real directory"), "dir symlink must be refused: {e}");
        assert!(
            !victim.join("bundle.json").exists(),
            "nothing may land in the symlink target"
        );

        // bridges/ itself symlinked
        let (_tmp2, state2) = state_for("bstore-dirsym2");
        std::fs::create_dir_all(&state2).unwrap();
        std::os::unix::fs::symlink(&victim, state2.join("bridges")).unwrap();
        let e = persist_bundle(&state2, &bundle_for("anything")).unwrap_err().to_string();
        assert!(e.contains("not a real directory"), "bridges symlink refused: {e}");
        assert!(!victim.join("bundle.json").exists());
        // load_bundle shares the guard
        let e = load_bundle(&state, "symname").unwrap_err().to_string();
        assert!(e.contains("not a real directory"), "load guard: {e}");
    }
}

/// T4 W6 drill: the `apply.lock` flock is held across the WHOLE persist — a second writer
/// must WAIT (never interleave into the first one's renames) and complete once the lock is
/// released. Pins the truthful claim the (corrected) comment makes: the flock serializes
/// concurrent writers; it does not close a single writer's guard window (that is the
/// guard-after-lock re-check, pinned in the internal harness).
#[test]
fn apply_lock_serializes_concurrent_persist_writers() {
    let (_tmp, state) = state_for("bstore-flock");
    let b1 = bundle_for("flock");
    persist_bundle(&state, &b1).unwrap(); // provisions the dir + apply.lock

    // hold the lock from THIS thread (free right now → the blocking LOCK_EX returns at once)
    let lock_path = state.join("bridges").join("flock").join("apply.lock");
    let holder = std::fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
    rustix::fs::flock(&holder, rustix::fs::FlockOperation::LockExclusive).unwrap();

    // a second persist on another thread must BLOCK while the lock is held
    let mut b2 = bundle_for("flock");
    b2.config_rev = "cafebabe-cafebabe".into();
    let state2 = state.clone();
    let b2_thread = b2.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = persist_bundle(&state2, &b2_thread).map_err(|e| e.to_string());
        tx.send(r).unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
        "the second persist must WAIT while apply.lock is held"
    );

    // release → the second persist completes and ITS bundle is canonical
    drop(holder);
    let r = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the second persist must complete after release");
    r.unwrap();
    let loaded = load_bundle(&state, "flock").unwrap().unwrap();
    assert_eq!(loaded.bundle, b2);
}
