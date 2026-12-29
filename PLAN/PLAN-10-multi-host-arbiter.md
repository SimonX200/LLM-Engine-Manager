# PLAN-10 · Multi-host operation & per-host arbiter (M10)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P10** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M10 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §4.7, §4.8 (registration subset), §4.4, §9 (authoritative — wins over this file) |
| Order | previous → [PLAN-09 · Auto-tune](PLAN-09-auto-tune.md) · next → [PLAN-11 · Resource telemetry](PLAN-11-resource-telemetry.md) |
| Depends on | [P7](PLAN-07-allocator-gpu-cpu.md) (**the arbiter is `lem-allocator`'s ledger moved to per-host authority — the crate exists so this is a move, not a rewrite**), [P2](PLAN-02-bridge-v1.md) (bridge boots from cached grant; reconnect/replay), [P4](PLAN-04-http-api-and-gui.md) (fleet UI, API), [P1](PLAN-01-spike-and-config-store.md) (server stays the sole git writer, §4.7) |
| Required by | [P11](PLAN-11-resource-telemetry.md) (the arbiter is the one sampler per device), [P12](PLAN-12-deployment-targets.md) (the node agent = arbiter + bridge children), [P13](PLAN-13-hardening-and-docs.md) |

## Goal

Requirement 19: one server for the cluster, **one `lem-arbiter` per host** as sole writer of that
host's VRAM/core ledger. Placement becomes `reserve → commit → release` with TTL leases and epoch
fencing — no distributed lock, no double-booking across nodes, and the §4.7 failure matrix true
instead of aspirational. `lem-arbiter` joins the workspace here (§18).

## Scope

- **`lem-arbiter` crate (§4.6, §18):** wraps `lem-allocator`'s ledger + fit math as a per-host
  service; registers the host inventory (GPUs, topology, cores, PSI) with the server. Lib-only
  (§19.2) — the `lem-node` binary that hosts it is completed by [P12](PLAN-12-deployment-targets.md);
  here it runs as a plain supervised process.
- **Reserve → commit → release (§4.7):** server asks each candidate host's arbiter
  (`reserve(bridge, need, policy)` → grant `{cards + UUIDs, cpulist, ledger row, estimate basis, epoch}`
  or refusal with numbers); commit when the bridge reports running under that grant; uncommitted
  reservations expire back into the pool.
- **Epoch fencing (§4.7):** every arbiter restart bumps its epoch; a bridge refuses to start under an
  older grant. This closes the "stale snapshot re-hands-out busy cards" hole.
- **Locality before asking (§4.7):** candidate filter = model paths/mounts readable +
  `host = { match = { … } }` labels; "weights on the other node's NVMe" is a refusal naming the host.
- **Node agent shape (§4.8, registration subset):** `lem-node` (same binary, agent role) boots →
  dials out → `hello{host_id, agent_version, build sha256, inventory_hash, bridges_running[]}` →
  `assign{bridges, policy_rev, heartbeat_s}`; `unassigned` for unknown bridge names, `missing_bridge`
  for expected-but-absent ones; bridges register as a sub-report of the agent (one socket per node).
  Full enrolment (keys, certificates) → [P12](PLAN-12-deployment-targets.md); here: pre-provisioned host ids.
- **Failure matrix implemented (§4.7):** server-loss (nothing moves, only new placements stop),
  arbiter-loss (ledger freezes, bridges run on cached grants, new starts refused
  `arbiter_unreachable`), host-gone (reservations expire at TTL, runs marked `host_lost`, re-place),
  both-return (arbiter rebuilds ledger **from live processes**, server reconciles, orphan grants
  released — this promotes the v0 bridge-report reconstruction of
  [P7](PLAN-07-allocator-gpu-cpu.md)/§15 *Ledger continuity (v0)*, unchanged in spirit, now with
  TTL and epochs around it).
- **Single-writer rules enforced (§4.7, §14):** arbiters and bridges never write git; one arbiter per
  host is the only ledger writer; the server's fleet view reconciles from reports.
- **Artifacts stay local, index global (§4.7):** run bytes live on the producing host (plus mirror
  roots from §5.3 policy finalized in [P13](PLAN-13-hardening-and-docs.md)); opening a log resolves to a fetch
  from that node or its mirror.
- **Fleet UI:** `/` shows engines × hosts × GPUs for real; `/hosts/{host}` live; placement decisions
  name the host and the arbiter's numbers (§9.1 "placement is visible").
- **Tune lease vs placement:** lease wins; a blocked bridge plans elsewhere (§9.1) — cross-checked
  against live [P9](PLAN-09-auto-tune.md) jobs.

## Not in this phase

- k3s operator/DaemonSet rendering, systemd units, `lem up`, host enrolment certificates,
  `supervision` modes → [P12](PLAN-12-deployment-targets.md). The arbiter here runs as a plain
  supervised process per host.
- Device-wide counter sampling (power/clocks/NVLink/PCIe) → [P11](PLAN-11-resource-telemetry.md); the
  "one reader per device" seat is created here (arbiter) but only VRAM/process-scoped reads happen.
- Multi-axis headroom (`power_w`, `dram_util` in the ledger) → [P11](PLAN-11-resource-telemetry.md).

## Acceptance (§13 row M10)

Two nodes place bridges concurrently with no double-booking; killing the server leaves every engine
running and refuses only new placements; a bridge refuses a grant from an arbiter with a stale epoch
instead of starting on busy cards. Demo against a **real** multi-node fleet (§13 note).

## Exit checklist

1. Concurrent-placement stress across two hosts: ledger invariant `Σ grants ≤ capacity` never violated.
2. Kill-server drill on a 2-node fleet: engines keep serving, new placement refused with a named reason, UI dark but engines not (§4.7 table).
3. Arbiter restart mid-lease: epoch bumps, old grants refused, no engine started twice on one card.
4. Yank a host (power cut): reservations expire at TTL, runs → `host_lost`, next start re-places; returning host rebuilds from live processes (§4.7).
5. `git log` after all of the above: the server is the only writer (§14).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q12** arbiter packaging (DaemonSet vs systemd vs both) — decided concretely at
  [P12](PLAN-12-deployment-targets.md); this phase keeps the arbiter supervisor-agnostic on purpose.
- **Q13** model distribution — the locality filter makes the "un-placeable, not copied" posture explicit; revisit whether v1 copies.

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Arbiter + node-agent protocol (`hello`/`assign`, sub-reports) | [P12](PLAN-12-deployment-targets.md) (DaemonSet / `lem-node.service` / `lem up` are three *supervisors* of this same agent, §4.9) |
| Grants with epochs, TTL leases | [P11](PLAN-11-resource-telemetry.md) (multi-axis ledger), [P13](PLAN-13-hardening-and-docs.md) |
| Local artifacts + global index | [P13](PLAN-13-hardening-and-docs.md) (mirror/retention policy) |
