//! The one-shot `run_bridge` door: the §4.4 validate-before-apply boot gate over the shared
//! session machinery, returning a `RunOutcome`. Moved verbatim out of the former `lib.rs`
//! monolith (T4c move-only split) — behaviour unchanged.

use crate::paths::BridgePaths;
use crate::R;
use crate::session::{prepare_session, run_session, PrepareError, SessionRequest};
use lem_proto::Bundle;
use std::path::Path;
use std::time::Duration;

#[derive(Debug)]
pub struct RunOutcome {
    pub run_id: String,
    pub records: u64,
    pub exit_code: Option<i32>,
    pub crash_class: String,
    pub artifact_bytes: Vec<u8>,
}

pub fn run_bridge(
    b: &Bundle,
    paths: &BridgePaths,
    secrets_dir: Option<&Path>,
) -> R<RunOutcome> {
    // §4.4 boot gate (review B1): a persisted bundle is validated BEFORE any spawn or state
    // write — a hand-edited or corrupt-but-parseable cache is refused, never executed.
    if let Err(reports) = crate::validate::validate_bundle(
        b,
        crate::validate::PolicyLimits::default(),
    ) {
        return Err(format!(
            "bundle failed validation at boot (§4.4 validate-before-apply): {}",
            crate::validate::join_reports(&reports)
        )
        .into());
    }
    let prepared = match prepare_session(b, paths, secrets_dir) {
        Ok(p) => p,
        Err(PrepareError::MissingSecrets { missing }) => {
            // waiting_for_secret, not a crash loop (§4.4); wire string from BridgeState.
            crate::state::write_waiting_for_secret(paths, &b.bridge, &missing)?;
            return Err(format!("missing_secret: {}", missing.join(",")).into());
        }
        Err(PrepareError::Failed(e)) => return Err(e.into()),
    };
    let outcome = run_session(SessionRequest {
        bundle: b,
        paths,
        prepared: &prepared,
        stop: None,
        drain_timeout: Duration::ZERO,
        on_event: None,
        collect_artifact: true,
    })?;
    Ok(RunOutcome {
        run_id: outcome.run_id,
        records: outcome.records,
        exit_code: outcome.exit_code,
        crash_class: outcome.crash_class,
        artifact_bytes: outcome.artifact_bytes,
    })
}
