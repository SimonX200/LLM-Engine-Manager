//! §4.4 bundle persistence: atomic `bundle.json` + fsync + single-level `bundle.prev.json`
//! rotation, plus the boot-policy loader with a degraded fallback from the previous copy.
//!
//! Hardening (round-1 review of T1–T3): `bundle.json` carries a FLATTENED self-hash envelope
//! (`schema_version` + `sha256` beside the Bundle fields — readers unaffected, loader verifies
//! the recomputed hash before use); the previous copy is rotated ONLY when the current bytes
//! still parse+hash (a corrupt canonical never clobbers the good backup); bridge names are
//! validated as path segments on both persist and load, with an identity guard that the file
//! under `bridges/<name>/` describes `<name>`; temporaries are unique (`bundle.<pid>.<n>.tmp`),
//! files are 0600, dirs 0700, reads/writes refuse symlinks (`O_NOFOLLOW`), and persist holds an
//! advisory `flock` on `apply.lock` so concurrent writers queue instead of interleaving.
//!
//! Layout (§4.4): `<state_dir>/bridges/<name>/bundle.json` is canonical and `bundle.prev.json`
//! is the single-level backup of the immediately previous canonical bytes. There is no deeper
//! history on disk: §4.4 specifies one `bundle.prev.json`; git remains authoritative for
//! revision history, so a diverged cache is drift to report, never something the bridge edits.
//!
//! Transitional asymmetry (T3+T4a, documented in both this module and `crates/lem/src/main.rs`):
//! the only production writer today is the CLI `lem bridge push` — it calls
//! `BridgePaths::apply_bundle` (validate-before-persist). `persist_bundle` below is the RAW
//! writer: `pub` only for tests and the deliberate boot-gate drill, never for production use.
//! The authoritative reader is the bridge (`load_bundle`). T8's push-over-transport delivers
//! bundles to the bridge process itself and retires the CLI's direct client-side write; the
//! on-disk shape and the atomic writer below stay unchanged by that move.

use crate::R;
use lem_proto::{validate_bridge_name, Bundle};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub const BUNDLE_FILE: &str = "bundle.json";
pub const BUNDLE_PREV_FILE: &str = "bundle.prev.json";
/// Temp-name PREFIX — real temporaries are `bundle.<pid>.<n>.tmp` (unique per writer so two
/// concurrent persists cannot interleave into one tmp; §4.4 durability review M6).
pub const BUNDLE_TMP_FILE: &str = "bundle.tmp";
pub const BUNDLE_PREV_TMP_FILE: &str = "bundle.prev.tmp";
const APPLY_LOCK: &str = "apply.lock";
const SCHEMA_VERSION: u32 = 1;
static TMP_COUNTER: AtomicU32 = AtomicU32::new(0);

/// On-disk envelope (review M5, self-hash integrity). `#[serde(flatten)]` keeps every Bundle
/// field at the TOP level so existing readers (verify.sh, cli tests, future tooling) keep
/// parsing unchanged while two extra keys ride along: `schema_version` and `sha256` — the
/// `content_sha256()` of the bundle object itself. `load_bundle` RECOMPUTES and compares before
/// any use: a hand-edited `bundle.json` fails with `bundle_sha_mismatch` instead of booting.
/// A future Bundle field literally named `sha256`/`schema_version` would collide — reserved.
#[derive(serde::Serialize, serde::Deserialize)]
struct BundleEnvelope {
    schema_version: u32,
    sha256: String,
    #[serde(flatten)]
    bundle: Bundle,
}

fn envelope_bytes(b: &Bundle) -> R<Vec<u8>> {
    let env = BundleEnvelope {
        schema_version: SCHEMA_VERSION,
        sha256: b.content_sha256(),
        bundle: b.clone(),
    };
    Ok(serde_json::to_vec_pretty(&env)?)
}

fn parse_bundle_bytes(bytes: &[u8]) -> R<Bundle> {
    let env: BundleEnvelope = serde_json::from_slice(bytes)
        .map_err(|e| err_box(format!("bundle.json corrupt ({e})")))?;
    if env.schema_version != SCHEMA_VERSION {
        return Err(err_box(format!(
            "bundle.json schema_version {} unsupported (expected {SCHEMA_VERSION})",
            env.schema_version
        )));
    }
    let recomputed = env.bundle.content_sha256();
    if !recomputed.eq_ignore_ascii_case(&env.sha256) {
        return Err(err_box(format!(
            "bundle_sha_mismatch: stored {} != recomputed {recomputed}",
            env.sha256
        )));
    }
    Ok(env.bundle)
}

fn tmp_name(prefix_base: &str) -> String {
    // bundle.<pid>.<n>.tmp / bundle.prev.<pid>.<n>.tmp — still matched by *.tmp residue scans.
    let stem = prefix_base.trim_end_matches(".tmp");
    format!(
        "{stem}.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// §4.5: the bridge name is a path segment here — never let an unvalidated name traverse.
fn checked_bridge_dir(state_dir: &Path, name: &str) -> R<PathBuf> {
    validate_bridge_name(name)
        .map_err(|why| err_box(format!("bad bridge name {name} (§4.5 slug rules, reserved words): {why}")))?;
    let bridges = state_dir.join("bridges");
    // Round-2 MAJOR-3: validating the NAME is not enough — a symlink at `bridges` or
    // `bridges/<name>` redirects EVERY subsequent create/rename/chmod/fsync outside the
    // state root (O_NOFOLLOW protects only the final file). Each intermediate component must
    // be absent or a real directory. state_dir itself is the operator's choice and not
    // resolved further. TOCTOU on these components is mitigated (not eliminated) by the
    // 0700 directory modes; the supervisor (T4b) additionally holds apply.lock.
    for comp in [bridges.as_path(), bridges.join(name).as_path()] {
        match std::fs::symlink_metadata(comp) {
            Ok(md) if md.file_type().is_dir() => {}
            Ok(md) => {
                return Err(err_box(format!(
                    "state path {} is not a real directory ({}; symlinked state dirs are refused, §4.4)",
                    comp.display(),
                    if md.file_type().is_symlink() { "symlink" } else { "file" }
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bridges.join(name))
}

/// Clear marker carried by a degraded load result (current `bundle.json` corrupt, previous
/// `bundle.prev.json` used instead). `PersistedBundle::degraded_marker` exposes it verbatim.
pub const DEGRADED_MARKER: &str = "degraded: using previous bundle";

pub fn bundle_path(state_dir: &Path, name: &str) -> PathBuf {
    state_dir.join("bridges").join(name).join(BUNDLE_FILE)
}

pub fn bundle_prev_path(state_dir: &Path, name: &str) -> PathBuf {
    state_dir
        .join("bridges")
        .join(name)
        .join(BUNDLE_PREV_FILE)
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
/// Read a state file refusing anything but a regular file, with O_NOFOLLOW so a planted
/// symlink (bundle.json → /etc/passwd etc.) can never be followed (review minors 14/17).
#[cfg(unix)]
fn read_regular_nofollow(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::os::unix::fs::OpenOptionsExt;
    let md = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !md.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("{} is not a regular file (symlink/dir refused)", path.display()),
        ));
    }
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut buf)?;
    Ok(Some(buf))
}

/// Exclusive advisory lock for one bridge's apply/persist path (review M6). Blocking LOCK_EX:
/// today the CLI push is the only writer; T4's supervisor and T8's transport will contend
/// correctly by construction. The fd (and thus the lock) drops when the returned File drops.
fn acquire_apply_lock(dir: &Path) -> R<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(APPLY_LOCK);
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)?;
    rustix::fs::flock(&f, rustix::fs::FlockOperation::LockExclusive)?;
    Ok(f)
}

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
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600) // private state (review minor 19)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(tmp)?;
    f.write_all(bytes)?;
    // fsync file CONTENTS before the rename so a crash cannot leave a renamed-but-empty target
    f.sync_all()?;
    Ok(())
}

/// The one authoritative apply-path entrypoint (review B1): **validate → persist**, in that
/// order, in a single call so no caller can forget the gate. Today the CLI `bridge push` uses
/// it; T8's transport push must route through here too. Validation failure means NOTHING is
/// written to disk.
pub fn apply_bundle(
    state_dir: &Path,
    b: &Bundle,
    limits: crate::validate::PolicyLimits,
) -> R<()> {
    crate::validate::validate_bundle(b, limits).map_err(|reports| {
        err_box(format!(
            "bundle rejected by validation (§4.4 validate-before-apply): {}",
            crate::validate::join_reports(&reports)
        ))
    })?;
    persist_bundle(state_dir, b)
}

/// RAW writer — production must call [`apply_bundle`] (validation first). `pub` only so tests
/// and the boot-gate drill can deliberately bypass the gate (documented exception).
///
/// Atomically persist `<state_dir>/bridges/<bundle.bridge>/bundle.json` (§4.4).
///
/// Order (after name validation + `apply.lock` flock):
/// 1. serialize the self-hash envelope; write to a unique `bundle.<pid>.<n>.tmp` in the SAME
///    directory (0600, O_NOFOLLOW) and `File::sync_all` it;
/// 2. if the current `bundle.json` exists AND parses+hash-checks, rotate its exact bytes to
///    `bundle.prev.json` (single-level backup; atomic via its own tmp) BEFORE replacing;
///    a corrupt current is replaced WITHOUT clobbering the backup;
/// 3. rename the synced tmp over `bundle.json`;
/// 4. fsync the directory fd (and the parent chain on first persist) so the rename is durable.
///
/// Failures before the canonical rename leave the previous `bundle.json` intact and clean up
/// any tmp residue. (The rename itself is atomic; a directory-fsync failure after it returns
/// Err with the new bundle already swapped in — no half-written file can exist at either point.)
pub fn persist_bundle(state_dir: &Path, b: &Bundle) -> R<()> {
    persist_bundle_with_fault(state_dir, b, None)
}

fn persist_bundle_with_fault(state_dir: &Path, b: &Bundle, fault: Option<FaultStage>) -> R<()> {
    // §4.5: the name is a path segment — validate before touching the filesystem (review B3).
    let dir = checked_bridge_dir(state_dir, &b.bridge)?;
    let bridges_dir = state_dir.join("bridges");
    let dir_existed = dir.is_dir();
    std::fs::create_dir_all(&dir)?;
    // private state: dirs 0700 (review minor 19)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bridges_dir, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    // preserve prior provisioning: the per-bridge WAL dir lives beside the bundle cache
    std::fs::create_dir_all(dir.join("wal"))?;

    // Serialize apply/persist for this bridge (review M6): unique tmp names PLUS an advisory
    // flock so two writers queue instead of interleaving.
    let _lock = acquire_apply_lock(&dir)?;

    let cur = dir.join(BUNDLE_FILE);
    let prev = dir.join(BUNDLE_PREV_FILE);
    let tmp_cur = dir.join(tmp_name(BUNDLE_TMP_FILE));
    let tmp_prev = dir.join(tmp_name(BUNDLE_PREV_TMP_FILE));

    // Rotate the previous copy ONLY if it is a regular file that still parses+hash-checks
    // (review W2): a corrupted canonical file must never clobber the last good backup.
    let previous_bytes: Option<Vec<u8>> = match read_regular_nofollow(&cur) {
        Ok(Some(bytes)) => match parse_bundle_bytes(&bytes) {
            Ok(_) => Some(bytes),
            Err(_) => None,
        },
        Ok(None) => None,
        Err(e) => {
            // e.g. symlinked or non-regular current: refuse rather than lose data paths
            return Err(e.into());
        }
    };

    let bytes = envelope_bytes(b)?;

    let result: R<()> = (|| {
        write_tmp_synced(&tmp_cur, &bytes)?;
        if fault == Some(FaultStage::AfterTmpSync) {
            return Err(err_box("fault injection: after tmp sync"));
        }

        // Rotate BEFORE replacing the canonical file: prev content equals what was there,
        // byte-for-byte (envelope bytes include the self-hash over everything).
        if let Some(prev_bytes) = &previous_bytes {
            write_tmp_synced(&tmp_prev, prev_bytes)?;
            std::fs::rename(&tmp_prev, &prev)?;
        }
        if fault == Some(FaultStage::BeforeRename) {
            return Err(err_box("fault injection: before rename"));
        }

        std::fs::rename(&tmp_cur, &cur)?;
        fsync_dir(&dir)?;
        // first persist also fsyncs the parent chain so the new directory entry is durable
        if !dir_existed {
            fsync_dir(&bridges_dir)?;
            fsync_dir(state_dir)?;
        }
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
    let dir = checked_bridge_dir(state_dir, name)?;
    let cur = dir.join(BUNDLE_FILE);
    let cur_bytes = match read_regular_nofollow(&cur) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let finish = |bundle: Bundle| -> R<PersistedBundle> {
        // identity guard: the file under bridges/<name> must be ABOUT <name> (review B3)
        if bundle.bridge != name {
            return Err(err_box(format!(
                "bundle.bridge mismatch: file says {}, asked {name}",
                bundle.bridge
            )));
        }
        // §4.5 again defensively for pre-hardening files on disk
        validate_bridge_name(&bundle.bridge)
            .map_err(|w| err_box(format!("bad bridge name in bundle: {w}")))?;
        Ok(PersistedBundle {
            bundle,
            degraded: false,
        })
    };
    match parse_bundle_bytes(&cur_bytes) {
        Ok(bundle) => Ok(Some(finish(bundle)?)),
        Err(cur_err) => {
            let prev = dir.join(BUNDLE_PREV_FILE);
            let prev_bytes = match read_regular_nofollow(&prev) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    return Err(err_box(format!(
                        "{cur_err}; bundle.prev.json absent: no valid fallback"
                    )))
                }
                Err(e) => {
                    return Err(err_box(format!(
                        "{cur_err}; bundle.prev.json unusable ({e}): no valid fallback"
                    )))
                }
            };
            match parse_bundle_bytes(&prev_bytes) {
                Ok(bundle) => {
                    let mut pb = finish(bundle)?;
                    pb.degraded = true;
                    Ok(Some(pb))
                }
                Err(prev_err) => Err(err_box(format!(
                    "{cur_err}; bundle.prev.json also corrupt ({prev_err}): no valid fallback"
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
}
