//! Small filesystem-hardening helpers shared by the bridge's state writers (T4 review wave).
//!
//! `atomic_write` exists because the status.json readers (`lem-bridge status`, the drills,
//! future tooling) must never observe an empty or half-written document: the old
//! truncate-then-write (`std::fs::write`) could — a reader landing between the truncate and
//! the write saw 0 bytes (T4 W2). The rename is the atomicity mechanism; no fsync here —
//! status.json is observability (the WAL and the bundle are the durable truth), so a crash
//! may leave the previous document in place, never a torn one.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically replace `path` with `bytes`: write a UNIQUE temporary in the SAME directory
/// (O_CREAT|O_EXCL|O_WRONLY|O_NOFOLLOW, mode 0600) and `rename(2)` it over the target.
///
/// A reader therefore sees either the previous or the new complete document — never an
/// empty or truncated one (T4 W2). The temporary name carries the pid PLUS a per-process
/// counter (not the bare `status.json.tmp.<pid>` the review suggested): concurrent writers
/// WITHIN one process share a pid — the W2 drill alone runs 50 threads — and O_EXCL would
/// collide on the bare form. Cross-process uniqueness rides on the pid (the same argument
/// `bundle_store`'s `bundle.<pid>.<n>.tmp` naming already makes). O_EXCL + O_NOFOLLOW still
/// refuse a planted symlink at the temporary path. On any failure the temporary is removed
/// and the target is untouched.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let stem = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = parent.join(format!(
        "{stem}.tmp.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        // create_new = O_CREAT|O_EXCL: never clobber an existing path (planted symlink/residue)
        .create_new(true)
        .mode(0o600) // private state (same mode class as bundle.json, review minor 19)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&tmp)?;
    let result = f.write_all(bytes);
    drop(f);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
#[path = "internal_tests/fsutil.rs"]
mod internal_tests;