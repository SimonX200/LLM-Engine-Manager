# PLAN-02 · Bridge v1 (M2)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P2** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M2 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §4.2, §4.4, §4.5, §6, §10 (authoritative — wins over this file) |
| Order | previous → [PLAN-01 · Spike & config store](PLAN-01-spike-and-config-store.md) · next → [PLAN-03 · Log extraction](PLAN-03-log-extraction.md) |
| Depends on | [P1](PLAN-01-spike-and-config-store.md): git store + definitions + bundle cache shape + run records |
| Required by | [P3](PLAN-03-log-extraction.md) (ingest hook), [P4](PLAN-04-http-api-and-gui.md) (live view needs bridge reports), [P7](PLAN-07-allocator-gpu-cpu.md) (grants, masks, inventory), [P10](PLAN-10-multi-host-arbiter.md) (cached grants, epoch-aware bridge), [P12](PLAN-12-deployment-targets.md) (the thing that gets deployed) |

## Goal

Turn the spike's line reader into the production bridge: **one static musl binary with zero engine
knowledge**, whose behaviour is fully determined by the bundle it was given — receive, validate,
persist, spawn, supervise, log, buffer, replay, report drift (§4.2, §4.4).

## Scope

- **Bundle lifecycle (§4.4):** push on commit *and* pull on connect (presenting the bridge name, §4.5);
  validate against the definition schema **before** applying; atomic `bundle.json` + `fsync` +
  `bundle.prev.json` in `bridge-state/`; content hash (sha256) reported in every status frame.
- **Boot policy:** load persisted bundle → start engine after `start_delay_s` **without waiting for the
  server**; `missing_secret` ⇒ state `waiting_for_secret`, not a crash loop.
- **Secrets:** resolve `secret: <name>` locally from the read-only `0400` dir; containment of
  `env_file`/secret paths; redacted `rendered.argv.json`; values scrubbed by the bridge itself (§4.4).
- **Spawn & supervise (§4.2):** argv template render (one grammar, §11), env map, cwd, user, ulimits;
  start/stop/restart, graceful drain, kill-after-timeout, restart-with-backoff, crash classification
  by exit signal; `pid_match` re-adoption of an engine it did not start.
- **Transport:** outbound-only HTTPS + WebSocket (§15) with reconnect + local buffering — the bridge's
  client is the real one already. Server side: per §15's *M2–M3 test transport* row (review A1),
  reconnect and replay are exercised against a **dev-only loopback harness** (authenticated socket,
  JSONL frames, never shipped); **no `lem-http` crate yet** — it lands in
  [P4](PLAN-04-http-api-and-gui.md) and replaces the harness endpoint-for-endpoint. The bridge must
  never depend on web framework code.
- **WAL + replay:** JSONL logs, WAL per run; on reconnect replay by `run_id`, idempotent, deduped by
  `(run_id, seq)`; reconcile reports `bridge_behind` / `bridge_ahead` / `in_sync`.
- **Bridge-side telemetry (§4.2):** own CPU time, RSS, VRAM held; `/metrics`/health poll per
  `probe.toml`. Device-wide counters deliberately **not** here — arbiter only (§9.3,
  [P11](PLAN-11-resource-telemetry.md)).
- **Drift report:** return the argv/env actually launched for server-side comparison (§10).
- **Actions:** `load` / `unload` / `restart` / `stop` / `collect-evidence` mapped declaratively from
  `actions.toml` (§4.3) — execution exists, *placement* of load comes later in P7.
- **Size/perf gates:** `< 15 MB` static binary, `regex-lite`, `p95 idle CPU < 0.5 %`, `≥ 5 MB/s` log
  throughput per engine (§4.2) — measured in CI, not estimated.

## Not in this phase

- Full §7 extraction evaluation beyond the P1 hook → [P3](PLAN-03-log-extraction.md).
- `taskset` / `sched_setaffinity` / cgroup limits and grant-aware starts → [P7](PLAN-07-allocator-gpu-cpu.md) / [P10](PLAN-10-multi-host-arbiter.md).
- Node agent, DaemonSet, systemd units → [P12](PLAN-12-deployment-targets.md); the bridge here is a
  plain process the P1-style `lem` CLI can supervise locally.
- Registration handshake with `hello/assign` → [P10](PLAN-10-multi-host-arbiter.md) (sub-report shape) and [P12](PLAN-12-deployment-targets.md) (enrolment).

## Acceptance (§13 row M2)

Server offline 5 min: engine unaffected, bridge boots from its persisted bundle, no log loss, replays
on reconnect. Demonstrated against a **real** engine under real load (§13 note).

## Exit checklist

1. Pull the plug drill: kill server for 5 min mid-load; zero lost lines after replay (`(run_id, seq)`
   dedup verified), WAL intact, engine never notices.
2. Reboot the host process tree: engine comes back from `bridge-state/` before the server answers.
3. `waiting_for_secret` state visible and stable with a missing secret file (no crash loop).
4. `cargo deny` + binary-size check green in CI (§4.2 gates).
5. A second identical bridge (`-a`/`-b` fixture from [P1](PLAN-01-spike-and-config-store.md)) runs concurrently without WAL/status collision.

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q3** hot reload reach — `apply = "hot"` policy exists but which engines honour it decides
  [P5](PLAN-05-engine-definitions.md) definitions.

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Bundle validation + persistence + boot policy | [P10](PLAN-10-multi-host-arbiter.md) (boot from cached grant), [P12](PLAN-12-deployment-targets.md) |
| Supervise/drain state machine + `pid_match` adoption | [P7](PLAN-07-allocator-gpu-cpu.md) (restart with plan), [P9](PLAN-09-auto-tune.md) (candidate runs), [P12](PLAN-12-deployment-targets.md) (`supervision = "systemd"`) |
| WAL + `(run_id, seq)` replay | [P6](PLAN-06-history-and-search.md) (log completeness), [P10](PLAN-10-multi-host-arbiter.md) (reconnect semantics) |
| Status frames (revision, hash, drift) | [P4](PLAN-04-http-api-and-gui.md) (live view), [P13](PLAN-13-hardening-and-docs.md) (drift detection) |
