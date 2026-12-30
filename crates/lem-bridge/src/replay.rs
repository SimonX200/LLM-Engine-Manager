//! WAL replay driver (P2/T6) — the deduplicated, deterministically ordered view of
//! one run's write-ahead log. This is the module PLAN-02 exit #1 demands ("replay by
//! run id", §4.2) and that the T8 transport will consume on reconnect: it layers the
//! §4.4 dedup contract on top of [`crate::wal::WalReader`] (the physical layer: part
//! discovery, NOFOLLOW, torn-tail recovery, seq/run integrity) and adds nothing the
//! reader does not already guarantee about ORDER or PHYSICAL damage tolerance.
//!
//! ## Why a separate module (not more `wal.rs`)
//!
//! `wal.rs` answers "what is physically on disk and is it trustworthy?"; this module
//! answers "what is the run's canonical record stream, once?". The split keeps the
//! reader's gates testable without dedup noise, gives T8 one obvious import
//! (`lem_bridge::replay`), and mirrors the harness split (`tests/wal.rs` vs
//! `tests/replay.rs`). Dependency direction is one-way: `replay` → `wal` → `lem_proto`.
//!
//! ## THE dedup contract (PIN — §4.4 / §6.1, PLAN.md commit 0657ad9)
//!
//! The dedup key is exactly `(run_id, seq, update_idx)`:
//!
//! - `run_id` — `seq` is per-run (§6.2); the same seq in two runs is two different
//!   records. [`replay`] is per-run by construction; [`replay_runs`] never merges
//!   keys across runs, so cross-run seq collisions are legal and untouched.
//! - `seq` — the physical line's ingest sequence number.
//! - `update_idx` — the §6.1 `\r`-update counter: a physical line rewritten by
//!   carriage return yields records `(seq, 0), (seq, 1), (seq, 2), …` — DISTINCT
//!   keys that MUST all survive. A dedup implementation keying only `(run_id, seq)`
//!   would collapse them and is dead on arrival (pinned by
//!   `same_seq_updates_are_distinct_keys_and_all_survive`).
//!
//! **First-wins, later exact-key duplicates dropped.** A writer crash+retry may
//! have double-written a record; the FIRST complete write is the canonical one.
//!
//! ### PIN rationale: why first-wins (and when it is not observable)
//!
//! - **Byte-identical duplicate lines** (the double-write wrote the same bytes):
//!   first-wins and last-wins are OBSERVATIONALLY IDENTICAL — the surviving record
//!   is the same bytes either way. The choice cannot corrupt the stream; it is
//!   pinned only so the contract is total and the counter `dupes_dropped` is
//!   well-defined.
//! - **Same key, same `raw`, different ingest-derived fields** (a retry re-ingested
//!   the line: fresh `ingest_ts`/`mono_ns`, same payload): first-wins keeps the
//!   ORIGINAL ingest stamp — the record that actually hit the disk first is the
//!   canonical history. Last-wins would silently rewrite the run's timeline. This
//!   is where first-wins IS observable (pinned via `mono_ns`/`ingest_ts` in
//!   `duplicate_exact_records_collapse_first_wins`).
//! - **Same key, DIFFERENT `raw` payload**: NOT tolerated — provenance says one
//!   key = one line, so two different payloads under one key mean the log itself
//!   contradicts its own contract (a foreign writer, a bit-rotted append, a
//!   mislabeled file). Which write is canonical is undecidable from the data;
//!   the driver raises [`WalError::DedupConflict`] naming seq/update_idx and both
//!   raws (display-truncated) and ENDS the replay — a WAL is not trustworthy past
//!   it, same rule as every [`WalReader`] integrity error.
//!
//! ## Order (deterministic, inherited)
//!
//! Parts ascending (base `<run>.jsonl` = part 1, then numeric suffix order — NOT
//! lexicographic), per-part line order, first occurrence of a key keeps its
//! position. [`replay`] drains eagerly: the WAL is bounded (§6 caps one part; the
//! run total is the session's own output), and an eager scan means every integrity
//! error, every dedup conflict, and the FULL [`ReplayStats`] are available the
//! moment `replay()` returns `Ok` — T8 can iterate the result as many times as it
//! likes without re-reading disk or re-hitting errors mid-stream.
//!
//! ## Torn tail + holes (inherited from the reader)
//!
//! A crash torn tail on the LAST part is recovered-and-flagged, never an error
//! ([`ReplayStats::torn_tail`], [`ReplayStats::truncated_tail_bytes`]); a seq HOLE
//! (a refused write, T4 W4) passes through untouched — dedup never fills holes and
//! never renumbers. Symlinked part-shaped names and traversal-shaped run/bridge
//! ids are refused by the reader's gates before any byte is read ([`WalError::Io`]
//! ELOOP / [`WalError::Refused`]).
//!
//! ## Multi-run replay
//!
//! [`replay_runs`] replays SEVERAL runs in the CALLER's slice order — the driver
//! never reorders (filesystem order is not chronology; run ids carry a content
//! hash, not a timestamp, per [`crate::wal::latest`]). The caller decides
//! chronology via [`crate::wal::runs`] (sorted listing) or [`crate::wal::latest`]
//! (mtime heuristic) and passes the ids accordingly. Each run replays independently:
//! its own parts, its own key space, its own stats.

use crate::wal::{WalError, WalReader};
use lem_proto::LogRecord;
use std::collections::HashMap;
use std::path::Path;

/// Display-truncation bound for the `raw` payloads carried by
/// [`WalError::DedupConflict`]: long enough to recognize the line, short enough
/// that a pathological payload cannot bloat an error message or a status frame.
pub const RAW_PREVIEW_MAX: usize = 160;

/// `raw` truncated to at most [`RAW_PREVIEW_MAX`] bytes (char-boundary safe),
/// with a byte-count marker when truncated.
fn preview(raw: &str) -> String {
    if raw.len() <= RAW_PREVIEW_MAX {
        return raw.to_string();
    }
    let mut end = RAW_PREVIEW_MAX;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    let n = raw.len() - end;
    format!(
        "{}…(+{} byte{} truncated)",
        &raw[..end],
        n,
        if n == 1 { "" } else { "s" }
    )
}

/// Observability counters for ONE replayed run — the surface T8's transport and
/// the M2 "5-min offline replay" acceptance drill read. Complete when
/// [`replay`] returns `Ok` (the scan is eager); `records` counts the DEDUPLICATED
/// stream, `dupes_dropped` the exact-key duplicates discarded by first-wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayStats {
    /// Records in the deduplicated stream (first occurrences, in replay order).
    pub records: usize,
    /// Exact-key duplicates dropped (same `(run_id, seq, update_idx)` AND same
    /// `raw`; a differing payload under a seen key is a [`WalError::DedupConflict`],
    /// never a dropped dupe).
    pub dupes_dropped: usize,
    /// WAL parts discovered for the run (1 = no rotation).
    pub parts: usize,
    /// The last part ended mid-line (crash torn tail): complete lines before it
    /// were recovered; the tail itself is dropped, never an error.
    pub torn_tail: bool,
    /// Bytes in the torn tail (0 when `torn_tail` is false).
    pub truncated_tail_bytes: u64,
}

/// One run's replayed WAL: the deduplicated record stream, in deterministic order
/// (parts ascending, per-part line order), plus its [`ReplayStats`]. An immutable
/// value — iterating it twice yields identical bytes (replay idempotence).
#[derive(Debug)]
pub struct Replay {
    bridge: String,
    run_id: String,
    records: Vec<LogRecord>,
    stats: ReplayStats,
}

impl Replay {
    /// The bridge (state-root child) this run belongs to.
    pub fn bridge(&self) -> &str {
        &self.bridge
    }
    /// The run id this replay covers.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }
    /// The deduplicated record stream, in replay order.
    pub fn records(&self) -> &[LogRecord] {
        &self.records
    }
    /// Consume the replay, yielding the owned record stream.
    pub fn into_records(self) -> Vec<LogRecord> {
        self.records
    }
    /// Borrow the record stream as an iterator (stable across calls — the value
    /// never changes after [`replay`] returns).
    pub fn iter(&self) -> std::slice::Iter<'_, LogRecord> {
        self.records.iter()
    }
    /// The run's observability counters (complete at construction).
    pub fn stats(&self) -> ReplayStats {
        self.stats
    }
    /// Number of deduplicated records.
    pub fn len(&self) -> usize {
        self.records.len()
    }
    /// True when the run's WAL yielded no records (all lines torn, or an empty
    /// part set — `NoParts` is an error, so this means "opened, nothing left").
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// Replay ONE run's WAL as a deduplicated, deterministically ordered record
/// stream (§4.2 "replay by run id"; the §4.4 `(run_id, seq, update_idx)` key,
/// first-wins — see the module docs for the full contract and its PIN rationale).
///
/// `state_dir` is the bridge's state root (the same value [`BridgePaths::state_root`]
/// holds — see [`crate::paths::BridgePaths`]); `bridge` passes the §4.5 slug rules
/// and `run_id` the traversal gate, both via [`WalReader::open`]'s refusal gates
/// BEFORE any path is built. Errors: [`WalError::NoParts`] for a run with no parts,
/// [`WalError::Refused`] for bad names, [`WalError::Io`] for a refused open
/// (symlinked part, ELOOP), [`WalError::CorruptLine`]/[`WalError::Integrity`] from
/// the reader's scan, [`WalError::DedupConflict`] for a same-key payload conflict.
pub fn replay(state_dir: &Path, bridge: &str, run_id: &str) -> Result<Replay, WalError> {
    let mut reader = WalReader::open(state_dir, bridge, run_id)?;
    // Key space: within ONE run, `run_id` is constant, so the live key is
    // (seq, update_idx). Cross-run collisions never reach this map: each replay
    // call owns its run (§6.2 — seq is per-run; see [`replay_runs`]).
    // T6 review: map to the INDEX into `records`, not a cloned raw — exact comparison
    // without duplicating every payload (~2× raw → ~1×).
    let mut firsts: HashMap<(u64, u32), usize> = HashMap::new();
    let mut records: Vec<LogRecord> = Vec::new();
    let mut dupes_dropped = 0usize;
    while let Some(item) = reader.next() {
        let rec = item?; // reader integrity errors end the replay (trust rule)
        let key = (rec.seq, rec.update_idx);
        match firsts.get(&key) {
            None => {
                firsts.insert(key, records.len());
                records.push(rec);
            }
            Some(&first_idx) => {
                let first_raw = &records[first_idx].raw;
                if first_raw != &rec.raw {
                    // One key = one line (provenance): two payloads under one key
                    // is a contradiction the data cannot resolve — hard error.
                    return Err(WalError::DedupConflict {
                        seq: rec.seq,
                        update_idx: rec.update_idx,
                        first_raw: preview(first_raw),
                        second_raw: preview(&rec.raw),
                    });
                }
                // Exact-key duplicate with an identical payload: FIRST occurrence
                // wins; this later write is dropped (idempotent replay of a
                // writer crash+retry double-write).
                dupes_dropped += 1;
            }
        }
    }
    let stats = ReplayStats {
        records: records.len(),
        dupes_dropped,
        parts: reader.parts(),
        torn_tail: reader.truncated_tail(),
        truncated_tail_bytes: reader.truncated_tail_bytes(),
    };
    Ok(Replay {
        bridge: bridge.to_string(),
        run_id: run_id.to_string(),
        records,
        stats,
    })
}

/// Replay SEVERAL runs, in the CALLER's slice order — the driver never reorders.
/// Filesystem order is not chronology (run ids carry a content hash, not a
/// timestamp — [`crate::wal::latest`]); the caller picks the order via `runs()`
/// (sorted listing) or `latest()` (mtime heuristic) and passes the ids accordingly.
/// Each run replays independently (its own parts, its own `(seq, update_idx)` key
/// space, its own stats); the SAME seq in two runs is LEGAL and untouched (§6.2 —
/// seq is per-run).
///
/// Lazy: each run is opened (and fully scanned) as the iterator reaches it, so a
/// bad id in the middle of the slice yields its [`WalError`] at exactly that
/// position — earlier runs are unaffected, and a bad bridge name yields
/// [`WalError::Refused`] at every position. An empty slice yields nothing.
pub fn replay_runs<'a>(
    state_dir: &'a Path,
    bridge: &'a str,
    run_ids: &'a [String],
) -> impl Iterator<Item = Result<Replay, WalError>> + 'a {
    run_ids.iter().map(move |rid| replay(state_dir, bridge, rid))
}