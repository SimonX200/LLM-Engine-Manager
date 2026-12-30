//! §4.4 status.json writer bits that lived in the former `lib.rs` monolith: the
//! `waiting_for_secret` status door written by the one-shot `run_bridge` path. The supervisor
//! has its own richer `StatusWriter` (`supervisor.rs`) and is deliberately NOT touched here.

use crate::paths::BridgePaths;
use crate::R;
use lem_proto::{now_utc, BridgeState};

/// Write the §4.4 `waiting_for_secret` status.json for a bridge whose prepare step reached the
/// missing-secret WAIT state. Wire names come from `BridgeState`; `missing` is the unified
/// prefixed list (review E5). Extracted verbatim from `run_bridge` (T4c move-only split) — the
/// on-disk shape is byte-identical.
pub(crate) fn write_waiting_for_secret(
    paths: &BridgePaths,
    bridge: &str,
    missing: &[String],
) -> R<()> {
    let status = paths.dir(bridge).join("status.json");
    // T4 W2: the SAME atomic tmp+rename helper as the supervisor's StatusWriter — the
    // one-shot door must never expose a torn status.json to a concurrent reader either.
    crate::fsutil::atomic_write(
        &status,
        &serde_json::to_vec_pretty(&serde_json::json!({
            "state": serde_json::to_value(BridgeState::WaitingForSecret)?,
            "missing": missing,
            "at": now_utc()
        }))?,
    )?;
    Ok(())
}
