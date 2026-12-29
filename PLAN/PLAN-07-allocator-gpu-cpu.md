# PLAN-07 · Compute allocator: GPU VRAM, CPU cores, SMT (M7)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P7** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M7 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §9.1, §9.2, §4.7 (the single-host subset), §10 (authoritative — wins over this file) |
| Order | previous → [PLAN-06 · History & search](PLAN-06-history-and-search.md) · next → [PLAN-08 · Tool registry & MCP](PLAN-08-tool-registry-mcp.md) · **parallelizable with [P5](PLAN-05-engine-definitions.md) / [P6](PLAN-06-history-and-search.md)** |
| Depends on | [P2](PLAN-02-bridge-v1.md) (bridge applies masks, reports inventory/inherited masks, supervises restarts), [P4](PLAN-04-http-api-and-gui.md) (placement API + GPU views; plan/execute), [P3](PLAN-03-log-extraction.md) (`model_loaded` event, observed VRAM from logs), [P1](PLAN-01-spike-and-config-store.md) (placement written as one commit) |
| Required by | [P9](PLAN-09-auto-tune.md) (fit check refuses unplaceable candidates; `refit_check_each_round`), [P10](PLAN-10-multi-host-arbiter.md) (**the arbiter is this ledger moved to per-host authority**), [P11](PLAN-11-resource-telemetry.md) (multi-axis headroom extends this ledger), [P12](PLAN-12-deployment-targets.md) (soft: the supervisor must not fight the applied mask) |

## Goal

Requirements 6 + 16 + 17: the **server** decides where a bridge lands — GPU memory and CPU cores in
**one decision, one plan, one commit**. Free-VRAM search with many owners per card, `taskset`-grade
core management with an honest SMT policy, and arithmetic, actionable refusals. Ships as the
`lem-allocator` crate — pure fit math + ledgers, testable alone (§4.6), still driven server-locally on
one host; [P10](PLAN-10-multi-host-arbiter.md) moves authority to per-host arbiters unchanged in shape.

## Scope

**GPU (§9.1):**

- Inventory via NVML/AMD-SMI through `libloading` + `nvidia-smi -x -q`/sysfs fallback marked `degraded`
  (§15 no-cgo rule); UUIDs as identity; `stale` flag.
- Request shape `gpus = { vram_mib, placement = any|exclusive|pin|host, count }` in `desired.toml`.
- Per-card ledger: `measured_used + reserved + safety_margin`, **many owners per card**; ranking by
  real headroom → NUMA/topology → least disturbance.
- Need estimation: weights@quant + KV/context/slot + graph reserve + observed peaks of prior runs of
  the same `(model, config_rev, runtime_params)` — a different `mode` earns its own peak (§4.10);
  `first_run_uncertain` margin + **single-flight first runs** per `(model, quant, context class)` bounded by `first_run_wait_s`.
- Packing honesty: observed peak replaces estimate after each run; reservations raised on overshoot;
  nothing packed into negative observed headroom.
- `load` / `unload` lifecycle: load reports measured seconds via the `model_loaded` event; unload =
  graceful drain → release → policy (`keep idle` or stop); contention serialisation across bridges
  sharing a card; `pinned` never evicted (§9.1 end).
- Refusals with arithmetic + knobs (smaller context, fewer GPU layers, `count = 2`, another host,
  unload a named bridge).

**CPU (§9.2):**

- Inventory from sysfs topology + cgroup mask + isolated cores + OS reserve; cores exclusive by default.
- Request `cpu = { cores = N, ht = no|yes|prefer|any }`; **cores = logical threads** (§15); GUI/MCP show
  both readings (`16 threads on ≥16 physical cores`).
- HT double-key: host `allow_ht` **and** definition `threads_on_ht` (or explicit per instance) —
  otherwise refuse siblings (§9.2, §15 SMT row).
- Per-core ledger (`measured_busy + reserved + os_reserve`); ranking NUMA-to-GPU → least disturbance → core-id order.
- Joint placement: GPU first, cores on that socket; refusal names the socket and the knobs.
- Enforcement `launch.affinity = taskset | self (rustix) | cpuset` — **applied mask reported back**,
  mismatch = drift (§4.2, §10). Never hot: a placement change is a commit + planned restart via the P4 plan step (§9.2).
- Observation: `threads_overshoot`, `skew` (§9.2).

**Cross-cutting:**

- Placement written as one commit, visible on the bridge page: card set, ledger row, estimate vs
  observed (§9.1, §14 "one decision with one report").
- `/hosts/{host}/gpus` view populated (§8) for the single host.
- Scheduler-lite activates: labels + host match start filtering (still one host, but the code path is
  the real one).
- **Ledger continuity (v0) — owner decision 2026-12-29, review B3 option C:** a server restart
  **reconstructs** reservations from live bridge reports (bundles carry the grant, §4.4; bridges
  report `starting`/`ready` with their grant on reconnect) before the allocator's first placement;
  no separate ledger persistence in v0 — M10's arbiter inherits the doctrine (TTL/epoch), it does
  not reinvent it (§9.1, §15 *Ledger continuity (v0)*).

## Not in this phase

- Multi-host, `reserve → commit → release` RPC, TTLs, epoch fencing → [P10](PLAN-10-multi-host-arbiter.md)
  (the ledger is written here so that move is mechanical).
- Device-wide power/clocks/NVLink counters and multi-axis headroom (`power_w`, `dram_util`) →
  [P11](PLAN-11-resource-telemetry.md). This phase sticks to VRAM + cores + locality.
- Tune leases interacting with placement → [P9](PLAN-09-auto-tune.md).

## Acceptance (§13 row M7)

Three 3B bridges co-locate on one card; two bridges with the same definition and model run under
different names; a bridge launched under `taskset -c` reports the exact mask it got; a 16-core request
beside a GPU on a socket with 11 free cores is refused with the socket named; a `count = 2` start is
refused with the reason when VRAM is short. Demo against a **real** engine (§13 note).

## Exit checklist

1. All five §13-M7 scenarios scripted as integration tests against `lem-allocator` alone (§4.6 testability claim).
2. Double-start race: two concurrent placements of the same need never book the same memory twice (one writer per ledger, §4.7 preview).
3. Two simultaneous first-runs of one model on one card cannot both assume the card is theirs (single flight, §9.1).
4. A container that silently inherits a wider cpuset is reported as drift, not run silently (§9.2).
5. Kill/restart of a placed bridge reproduces the identical grant → diffable, no shuffle (§9.2 core-id order).
6. Server restart **during a live model load**: reservations are reconstructed from bridge reports
   before the next placement; no double-booking, the loading bridge is undisturbed (review B3).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q8** co-location cap (hard owners-per-card vs pure VRAM packing).
- **Q10** CPU oversubscription (`sharing = "share"` opt-in?).
- **Q13** model distribution — "un-placeable if the path isn't visible" must hold here for one host; revisit at [P10](PLAN-10-multi-host-arbiter.md).

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| `lem-allocator` ledger + fit math | [P10](PLAN-10-multi-host-arbiter.md) (arbiter = same crate, per-host authority), [P11](PLAN-11-resource-telemetry.md) (headroom axes added) |
| Placement commits + grant fields in run records | [P9](PLAN-09-auto-tune.md) (candidate comparability), [P13](PLAN-13-hardening-and-docs.md) |
| Mask/affinity enforcement + drift check | [P12](PLAN-12-deployment-targets.md) (`supervision = "systemd"` CPUAffinity interplay) |
