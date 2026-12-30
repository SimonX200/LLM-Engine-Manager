# lem-bridge

The long-lived engine supervisor (PLAN §4.2, §4.4, §6, §7, §11) — the component that actually
owns an engine process and its log stream.

## Purpose

Boot from a persisted, self-hashed bundle; validate before applying anything; render launch
templates locally; resolve secrets under strict mode/containment gates; spawn and supervise the
engine (backoff, crash-loop parking, graceful drain, adoption); parse+scrub the log stream and
write the local WAL so logs survive a server outage.

## Module map

- `bundle_store.rs` — atomic `bundle.json` (self-hash envelope, prev rotation, flock, modes)
- `validate.rs` — the §4.4 validate-before-apply gate (schema/desired/policy bounds/shapes/dry-run)
- `render.rs` — the §11 template grammar: one parser for CLI and bridge
- `secrets.rs` — §4.4 secret/env_file resolution (fd gates, mode matrix, containment, scrub set)
- `lib.rs` — `BridgePaths`, `run_bridge` (one-shot session), extraction-spec parsing + §7 caps
  (module split in progress under T4c: `paths/session/run/spec/status`)
- `supervisor.rs` — the supervised loop: single-instance lock, retry/backoff, drain, adopt,
  status transitions
- `wal.rs` — the per-run WAL reader (P2/T5): torn-tail recovery, seq/run integrity gates,
  rotation-part reassembly, run listing — the replay/transport foundation
- `replay.rs` — the WAL replay driver (P2/T6): deduplicated `(run_id, seq, update_idx)`
  record stream per run (first-wins, same-key payload conflict = hard error), multi-run
  replay in caller order, `ReplayStats` for the transport and the M2 replay drill
- `main.rs` — the `lem-bridge` binary: thin composition root (`run` / `status` / `stop`)

## Hard boundaries (§19)

No git writes (only the server commits). No web framework. No engine names in code — engine
specifics arrive exclusively through definitions/bundles. Depends on `lem-proto` only.
