//! §4.4 bundle-persistence unit tests moved verbatim out of the inline `mod tests` (T4c).
//! These four exercise crate-internal machinery (`envelope_bytes`, `persist_bundle_with_fault`,
//! `FaultStage`), so per the migration rules they stay unit tests in `src/internal_tests/`;
//! `use super::*` resolves against `bundle_store.rs` (the owner).
use super::*;
use crate::test_fixtures::{valid_bundle, TempDir};

fn bundle_for(name: &str) -> Bundle {
    let mut b = valid_bundle();
    b.bridge = name.into();
    b
}

fn files_with_suffix(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = std::fs::read_dir(&d).unwrap_or_else(|e| panic!("read_dir {d:?}: {e}"));
        for entry in rd {
            let entry = entry.unwrap_or_else(|e| panic!("read_dir entry in {d:?}: {e}"));
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.to_string_lossy().ends_with(suffix) {
                out.push(p);
            }
        }
    }
    out
}

fn state_for(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let state = tmp.path().join("state");
    (tmp, state)
}

#[test]
fn symlinked_bundle_is_refused_not_followed() {
    // review minors 14/17: symlink at the canonical path is never read through.
    #[cfg(unix)]
    {
        let (_tmp, state) = state_for("bstore-sym");
        let b = bundle_for("sym");
        let dir = state.join("bridges").join("sym");
        std::fs::create_dir_all(&dir).unwrap();
        let elsewhere = state.join("evil.json");
        std::fs::write(&elsewhere, envelope_bytes(&b).unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join(BUNDLE_FILE)).unwrap();
        let e = load_bundle(&state, "sym").unwrap_err().to_string();
        assert!(e.contains("not a regular file"), "symlink must be refused: {e}");
    }
}

#[test]
fn persist_leaves_no_tmp_residue_and_directory_fsync_path_is_taken() {
    let (_tmp, state) = state_for("bstore-atomic");
    let b = bundle_for("atomic");
    persist_bundle(&state, &b).unwrap();
    assert!(bundle_path(&state, "atomic").exists());
    assert!(
        files_with_suffix(&state, ".tmp").is_empty(),
        "persist left tmp residue: {:?}",
        files_with_suffix(&state, ".tmp")
    );
    assert!(!bundle_path(&state, "atomic").with_extension("tmp").exists());

    // Fault injection after the directory fsync call proves that path is actually exercised:
    // it returns Err rather than silently skipping fsync.
    let mut b2 = b.clone();
    b2.config_rev = "feedfacefeedface".into();
    let e = persist_bundle_with_fault(&state, &b2, Some(FaultStage::AfterDirSync))
        .unwrap_err()
        .to_string();
    assert!(e.contains("directory fsync"), "{e}");
    // rename happened atomically, so the new canonical file is present and no tmp remains
    let loaded = load_bundle(&state, "atomic").unwrap().unwrap();
    assert_eq!(loaded.bundle.config_rev, "feedfacefeedface");
    assert!(files_with_suffix(&state, ".tmp").is_empty());
}

#[test]
fn missing_bundle_is_none_and_reads_bundle_json_only() {
    let (_tmp, state) = state_for("bstore-missing");
    assert!(load_bundle(&state, "never-provisioned").unwrap().is_none());

    // even a valid stale prev copy must not satisfy the boot path: bundle.json is canonical
    let ghost_dir = state.join("bridges").join("ghost");
    std::fs::create_dir_all(&ghost_dir).unwrap();
    let ghost_prev = ghost_dir.join(BUNDLE_PREV_FILE);
    std::fs::write(
        &ghost_prev,
        envelope_bytes(&bundle_for("ghost")).unwrap(),
    )
    .unwrap();
    assert!(
        load_bundle(&state, "ghost").unwrap().is_none(),
        "load_bundle must read bundle.json only (prev alone is still None)"
    );
}

#[test]
fn pre_rename_failures_preserve_previous_bundle_and_clean_tmp() {
    let (_tmp, state) = state_for("bstore-fault");
    let b1 = bundle_for("fault");
    persist_bundle(&state, &b1).unwrap();
    let cur = bundle_path(&state, "fault");
    let first_bytes = std::fs::read(&cur).unwrap();

    let mut b2 = b1.clone();
    b2.model.sha256 = "9999999999999999".into();
    for stage in [FaultStage::AfterTmpSync, FaultStage::BeforeRename] {
        let e = persist_bundle_with_fault(&state, &b2, Some(stage))
            .unwrap_err()
            .to_string();
        assert!(e.contains("fault injection"), "{stage:?}: {e}");
        assert_eq!(
            std::fs::read(&cur).unwrap(),
            first_bytes,
            "previous bundle.json must stay intact after {stage:?} failure"
        );
        assert!(
            files_with_suffix(&state, ".tmp").is_empty(),
            "failed persist left tmp residue at {stage:?}"
        );
    }
    // canonical bundle is still the previous one, never half-written
    let loaded = load_bundle(&state, "fault").unwrap().unwrap();
    assert_eq!(loaded.bundle, b1);
    assert!(!loaded.degraded);
}

/// T4 W6 drill: `persist_bundle` must run the component guard TWICE — once before the lock
/// and once AFTER it (guard-after-lock). The counter is thread-local under cfg(test), so
/// this test's own thread sees exactly its own persist's guard calls. A good tree passes
/// the guard both times (the REFUSAL side is pinned by the symlink drills); the pin here is
/// the STRUCTURE: two guard invocations per persist, i.e. the post-lock re-check exists and
/// runs. (A full race drill is impossible in-process — the swap window is post-lock
/// syscalls inside our own process; see the residual-race note in bundle_store.rs.)
#[test]
fn persist_runs_the_component_guard_before_and_after_the_lock() {
    let (_tmp, state) = state_for("guard-after-lock");
    let b = bundle_for("guard-after-lock");
    GUARD_CALLS.with(|c| c.set(0));
    persist_bundle(&state, &b).unwrap();
    let calls = GUARD_CALLS.with(|c| c.get());
    assert_eq!(
        calls, 2,
        "persist must run the component guard before AND after the lock (guard-after-lock)"
    );
    // the good tree passes both guard runs — the bundle roundtrips
    let loaded = load_bundle(&state, "guard-after-lock").unwrap().unwrap();
    assert_eq!(loaded.bundle, b);
    assert!(!loaded.degraded);
}
