//! §4.4 bundle persistence: atomic `bundle.json` + fsync + single-level `bundle.prev.json`
//! rotation, plus the boot-policy loader with a degraded fallback from the previous copy.
//!
//! Layout (§4.4): `<state_dir>/bridges/<name>/bundle.json` is canonical and `bundle.prev.json`
//! is the single-level backup of the immediately previous canonical bytes. There is no deeper
//! history on disk: §4.4 specifies one `bundle.prev.json`; git remains authoritative for
//! revision history, so a diverged cache is drift to report, never something the bridge edits.
//!
//! Transitional asymmetry (T3, documented in both this module and `crates/lem/src/main.rs`):
//! the only writer today is the CLI `lem bridge push` — in the M0/M2 shape the CLI plays the
//! server and calls `BridgePaths::persist_bundle`, which delegates to `persist_bundle` below.
//! The authoritative reader is the bridge (`load_bundle`). T8's push-over-transport delivers
//! bundles to the bridge process itself and retires the CLI's direct client-side write; the
//! on-disk shape and the atomic writer below stay unchanged by that move.

use crate::R;
use lem_proto::Bundle;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const BUNDLE_FILE: &str = "bundle.json";
pub const BUNDLE_PREV_FILE: &str = "bundle.prev.json";
pub const BUNDLE_TMP_FILE: &str = "bundle.tmp";
pub const BUNDLE_PREV_TMP_FILE: &str = "bundle.prev.tmp";

/// Clear marker carried by a degraded load result (current `bundle.json` corrupt, previous
/// `bundle.prev.json` used instead). `PersistedBundle::degraded_marker` exposes it verbatim.
pub const DEGRADED_MARKER: &str = "degraded: using previous bundle";

fn bridge_dir(state_dir: &Path, name: &str) -> PathBuf {
    state_dir.join("bridges").join(name)
}

pub fn bundle_path(state_dir: &Path, name: &str) -> PathBuf {
    bridge_dir(state_dir, name).join(BUNDLE_FILE)
}

pub fn bundle_prev_path(state_dir: &Path, name: &str) -> PathBuf {
    bridge_dir(state_dir, name).join(BUNDLE_PREV_FILE)
}

/// Result of the boot-policy load. `degraded == true` means the canonical `bundle.json` could
/// not be parsed and the single-level `bundle.prev.json` backup was used instead; the marker
/// string is `DEGRADED_MARKER` ("degraded: using previous bundle") so callers/status can report
/// the degraded boot explicitly rather than silently.
#[derive(Debug, Clone, PartialEq)]
pub struct PersistedBundle {
    pub bundle: Bundle,
    pub degraded: bool,
}

impl PersistedBundle {
    /// `Some("degraded: using previous bundle")` iff this load fell back to `bundle.prev.json`.
    pub fn degraded_marker(&self) -> Option<&'static str> {
        self.degraded.then_some(DEGRADED_MARKER)
    }
}

fn err_box(msg: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(std::io::Error::new(std::io::ErrorKind::Other, msg.into()))
}

/// Test-only fault stage (cheap deterministic fault injection; no permissions/uid dependence).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaultStage {
    /// after `bundle.tmp` is written and fsynced, before rotation/rename
    AfterTmpSync,
    /// after `bundle.prev.json` rotation, before renaming over `bundle.json`
    BeforeRename,
    /// after the rename and directory fsync call, before returning Ok
    AfterDirSync,
}

/// Unix directory fsync: open the directory as a file descriptor and `fsync` it so the rename
/// metadata itself is durable (§4.4 atomic write + fsync).
#[cfg(unix)]
fn fsync_dir(dir: &Path) -> R<()> {
    let fd = File::open(dir)?;
    fd.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn fsync_dir(_dir: &Path) -> R<()> {
    Ok(())
}

fn write_tmp_synced(tmp: &Path, bytes: &[u8]) -> R<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp)?;
    f.write_all(bytes)?;
    // fsync file CONTENTS before the rename so a crash cannot leave a renamed-but-empty target
    f.sync_all()?;
    Ok(())
}

/// Atomically persist `<state_dir>/bridges/<bundle.bridge>/bundle.json` (§4.4).
///
/// Order:
/// 1. serialize `bundle.json` pretty bytes; write them to a `.tmp` file in the SAME directory
///    and `File::sync_all` it;
/// 2. if a previous `bundle.json` exists, rotate its exact bytes to `bundle.prev.json` (single-
///    level backup; written atomically through its own same-dir tmp + fsync + rename) BEFORE
///    replacing the canonical file;
/// 3. rename the synced tmp over `bundle.json`;
/// 4. fsync the directory fd so the rename is durable (unix).
///
/// Failures before the canonical rename leave the previous `bundle.json` intact and clean up
/// any tmp residue. (The rename itself is atomic; a directory-fsync failure after it returns
/// Err with the new bundle already swapped in — no half-written file can exist at either point.)
pub fn persist_bundle(state_dir: &Path, b: &Bundle) -> R<()> {
    persist_bundle_with_fault(state_dir, b, None)
}

fn persist_bundle_with_fault(state_dir: &Path, b: &Bundle, fault: Option<FaultStage>) -> R<()> {
    let dir = bridge_dir(state_dir, &b.bridge);
    std::fs::create_dir_all(&dir)?;
    // preserve prior provisioning: the per-bridge WAL dir lives beside the bundle cache
    std::fs::create_dir_all(dir.join("wal"))?;

    let cur = dir.join(BUNDLE_FILE);
    let prev = dir.join(BUNDLE_PREV_FILE);
    let tmp_cur = dir.join(BUNDLE_TMP_FILE);
    let tmp_prev = dir.join(BUNDLE_PREV_TMP_FILE);

    let previous_bytes: Option<Vec<u8>> = match std::fs::symlink_metadata(&cur) {
        Ok(m) if m.file_type().is_file() => Some(std::fs::read(&cur)?),
        Ok(_) => return Err(err_box(format!("{} is not a regular file", cur.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };

    let bytes = serde_json::to_vec_pretty(b)?;

    let result: R<()> = (|| {
        write_tmp_synced(&tmp_cur, &bytes)?;
        if fault == Some(FaultStage::AfterTmpSync) {
            return Err(err_box("fault injection: after tmp sync"));
        }

        // Rotate BEFORE replacing the canonical file: prev content must equal what was there,
        // byte-for-byte (bundle bytes include everything content_sha256 hashes).
        if let Some(prev_bytes) = &previous_bytes {
            write_tmp_synced(&tmp_prev, prev_bytes)?;
            std::fs::rename(&tmp_prev, &prev)?;
        }
        if fault == Some(FaultStage::BeforeRename) {
            return Err(err_box("fault injection: before rename"));
        }

        std::fs::rename(&tmp_cur, &cur)?;
        fsync_dir(&dir)?;
        if fault == Some(FaultStage::AfterDirSync) {
            return Err(err_box("fault injection: directory fsync failure"));
        }
        Ok(())
    })();

    if result.is_err() {
        // Remove temp residue; the previous bundle.json stays intact for pre-rename failures.
        let _ = std::fs::remove_file(&tmp_cur);
        let _ = std::fs::remove_file(&tmp_prev);
    }
    result
}

/// Boot-policy load (§4.4): read ONLY the canonical `bundle.json` on disk — never git, never
/// the server — so an offline bridge is self-sufficient. Missing `bundle.json` ⇒ `Ok(None)`
/// (never provisioned), even if a stale `bundle.prev.json` exists: the canonical copy is the
/// boot source.
///
/// Corrupt `bundle.json` is a distinct `Err` (not `None`) *with* a fallback attempt from the
/// single-level `bundle.prev.json`:
/// - current valid ⇒ `Ok(Some(PersistedBundle { degraded: false }))`;
/// - current corrupt + prev valid ⇒ `Ok(Some(PersistedBundle { degraded: true }))` whose marker
///   is `DEGRADED_MARKER` ("degraded: using previous bundle");
/// - current corrupt + prev absent/corrupt ⇒ `Err` naming both failures (no valid fallback).
pub fn load_bundle(state_dir: &Path, name: &str) -> R<Option<PersistedBundle>> {
    let cur = bundle_path(state_dir, name);
    if !cur.exists() {
        return Ok(None);
    }
    let cur_bytes = std::fs::read(&cur)?;
    match serde_json::from_slice::<Bundle>(&cur_bytes) {
        Ok(bundle) => Ok(Some(PersistedBundle {
            bundle,
            degraded: false,
        })),
        Err(cur_err) => {
            let prev = bundle_prev_path(state_dir, name);
            if !prev.exists() {
                return Err(err_box(format!(
                    "bundle.json corrupt ({cur_err}); bundle.prev.json absent: no valid fallback"
                )));
            }
            let prev_bytes = std::fs::read(&prev)?;
            match serde_json::from_slice::<Bundle>(&prev_bytes) {
                Ok(bundle) => Ok(Some(PersistedBundle {
                    bundle,
                    degraded: true,
                })),
                Err(prev_err) => Err(err_box(format!(
                    "bundle.json corrupt ({cur_err}); bundle.prev.json also corrupt ({prev_err}): no valid fallback"
                ))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{valid_bundle, TempDir};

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

    #[test]
    fn roundtrip_returns_equal_bundle_and_not_degraded() {
        let (_tmp, state) = state_for("bstore-rt");
        assert!(!state.join(".git").exists(), "bundle-state is never a git repo (§4.7)");
        let b = bundle_for("rt");
        persist_bundle(&state, &b).unwrap();
        assert!(!state.join(".git").exists(), "persist must never git-init bridge-state");
        let loaded = load_bundle(&state, "rt").unwrap().expect("persisted bundle must load");
        assert!(!loaded.degraded);
        assert_eq!(loaded.degraded_marker(), None);
        assert_eq!(loaded.bundle, b);
        assert_eq!(loaded.bundle.content_sha256(), b.content_sha256());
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

    #[test]
    fn missing_bundle_is_none_and_reads_bundle_json_only() {
        let (_tmp, state) = state_for("bstore-missing");
        assert!(load_bundle(&state, "never-provisioned").unwrap().is_none());

        // even a valid stale prev copy must not satisfy the boot path: bundle.json is canonical
        let ghost_dir = state.join("bridges").join("ghost");
        std::fs::create_dir_all(&ghost_dir).unwrap();
        let ghost_prev = ghost_dir.join(BUNDLE_PREV_FILE);
        std::fs::write(ghost_prev, serde_json::to_vec_pretty(&bundle_for("ghost")).unwrap()).unwrap();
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
}
