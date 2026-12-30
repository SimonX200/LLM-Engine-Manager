//! Path view of a bridge's runtime state (§4.4). Thin delegations to `bundle_store` — the
//! single authoritative persistence loader/writer. Moved verbatim out of the former `lib.rs`
//! monolith (T4c move-only split) — behaviour unchanged.

use crate::bundle_store;
use crate::R;
use lem_proto::Bundle;
use std::path::PathBuf;

/// Path view of a bridge's runtime state. The persistence/load logic lives in `bundle_store`
/// (single source: atomic tmp + fsync + dir-fsync + rotation + degraded prev fallback);
/// `persist_bundle`/`load_bundle` here are thin delegations kept for callers (CLI push, boot
/// path) and the existing unit surface.
///
/// Transitional asymmetry (T3): the CLI's `bridge push` plays the server and calls
/// `persist_bundle` here directly; the authoritative reader is `load_bundle` in `bundle_store`.
/// T8's push-over-transport delivers bundles to the bridge process itself, retiring the CLI's
/// direct write.
pub struct BridgePaths {
    pub state_root: PathBuf,
}
impl BridgePaths {
    pub fn dir(&self, name: &str) -> PathBuf {
        self.state_root.join("bridges").join(name)
    }
    pub fn bundle(&self, name: &str) -> PathBuf {
        self.dir(name).join(bundle_store::BUNDLE_FILE)
    }
    pub fn bundle_prev(&self, name: &str) -> PathBuf {
        self.dir(name).join(bundle_store::BUNDLE_PREV_FILE)
    }
    pub fn rendered(&self, name: &str) -> PathBuf {
        self.dir(name).join("rendered.argv.json")
    }
    pub fn wal(&self, name: &str) -> PathBuf {
        self.dir(name).join("wal")
    }

    /// boot-policy load (§4.4) through the single authoritative loader in `bundle_store`:
    /// reads `bundle.json` only; corrupt current falls back to `bundle.prev.json` with the
    /// `degraded` marker; both corrupt ⇒ Err; missing ⇒ None.
    pub fn load_bundle(&self, name: &str) -> R<Option<bundle_store::PersistedBundle>> {
        bundle_store::load_bundle(&self.state_root, name)
    }

    /// atomic write + fsync + dir-fsync + single-level prev rotation (§4.4), delegated to
    /// `bundle_store::persist_bundle` (same writer the CLI push uses today — transitional,
    /// retired by T8 transport push).
    pub fn persist_bundle(&self, b: &Bundle) -> R<()> {
        bundle_store::persist_bundle(&self.state_root, b)
    }

    /// §4.4 validate-before-apply gate + atomic persist in one call
    /// (`bundle_store::apply_bundle`). Every bundle writer must use THIS, not `persist_bundle`.
    pub fn apply_bundle(&self, b: &Bundle) -> R<()> {
        bundle_store::apply_bundle(&self.state_root, b, crate::validate::PolicyLimits::default())
    }
}
