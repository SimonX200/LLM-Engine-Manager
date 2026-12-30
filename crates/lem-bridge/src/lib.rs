//! lem-bridge — bundle persistence (§4.4: `bundle_store.rs`, atomic write + fsync + prev
//! rotation + degraded boot load), §4.4 secrets (`secrets.rs`: contained `secret:`/`env_file:`
//! resolution, mode gate, conservative scrub set, `waiting_for_secret` refs), validate-before-
//! apply (§4.4: `validate.rs`), §11 template render (`render.rs`), line reader with ingest
//! ordering (§6), declarative extraction (§7 subset), spawn (§4.2), supervised lifecycle
//! (`supervisor.rs`: single-instance lock, boot gate, waiting_for_secret retry, backoff /
//! crash-loop, drain, pid adoption). Depends on NO server crate — only lem-proto (§4.6/§19).
//! All engine behaviour comes from the bundle; there is no engine knowledge here (§10/§11):
//! grep this file for engine names and find none.
//!
//! T4c move-only split: the former `lib.rs` monolith is now a module node — the topic modules
//! (`paths`, `spec`, `session`, `run`, `state`) hold the implementation. This file declares them
//! and re-exports the public surface so downstream (`lem`, `supervisor`, `validate`) compiles
//! unchanged.

pub mod bundle_store;
mod fsutil;
pub mod paths;
pub mod render;
pub mod run;
pub mod secrets;
pub mod session;
pub mod spec;
// Shared bundle fixtures. Exposed WITHOUT the `cfg(test)` gate (T4c test extraction) so
// the crate's integration tests under `tests/` can reuse `valid_bundle`/`negative_bundle`/
// `reports_for`/`TempDir`; `#[doc(hidden)]` keeps it out of the documented public API — it is
// test-only surface, not a real dependency edge.
#[doc(hidden)]
pub mod test_fixtures;
pub mod state;
pub mod supervisor;
pub mod validate;
// P2/T6: the WAL replay driver — the deduplicated `(run_id, seq, update_idx)` view of
// one run's WAL (first-wins, payload-conflict hard error). Layers on `wal` (the physical
// reader); see the module docs for the dedup contract and its PIN rationale.
pub mod replay;
// P2/T5: the per-run WAL reader — replay/transport foundation (torn-tail recovery,
// seq/run integrity, rotation-part reassembly, run listing). See the module docs for
// the durability scope and the PIN-DECISION on the part layout.
pub mod wal;

// Public surface preserved EXACTLY — the `lem` crate imports `run_bridge`/`BridgePaths` from the
// crate root and the `render`/`bundle_store` modules by path.
pub use paths::BridgePaths;
pub use run::{run_bridge, RunOutcome};
pub use spec::{
    CompiledSpec, ExtractSpec, MAX_RULES_PER_SPEC, MAX_SPEC_BYTES, RULE_COMPILED_SIZE_LIMIT,
};
pub use replay::{replay, replay_runs, Replay, ReplayStats};
pub use wal::{WalError, WalReader};

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

// Crate-internal re-exports: `supervisor.rs` and `validate.rs` address these via `crate::…`, so
// keeping them at the crate root leaves those modules' `use` headers untouched.
pub(crate) use session::{prepare_session, run_session, PrepareError, SessionEvent, SessionRequest};
pub(crate) use spec::spec_check;

// ---------------------------------------------------------------- tests (fixture-driven, §17.6)
