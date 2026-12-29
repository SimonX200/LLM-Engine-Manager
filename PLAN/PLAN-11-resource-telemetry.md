# PLAN-11 · Resource telemetry (M11)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P11** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M11 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §9.3, §4.7 (one-sampler rule), §4.2 (bridge-side scope) (authoritative — wins over this file) |
| Order | previous → [PLAN-10 · Multi-host arbiter](PLAN-10-multi-host-arbiter.md) · next → [PLAN-12 · Deployment targets](PLAN-12-deployment-targets.md) |
| Depends on | [P10](PLAN-10-multi-host-arbiter.md) (the arbiter exists and is the only legitimate device-wide reader), [P7](PLAN-07-allocator-gpu-cpu.md) (ledger this phase extends with more axes), [P3](PLAN-03-log-extraction.md) (hardware series live **beside** §7 log metrics, tagged by `source`), [P4](PLAN-04-http-api-and-gui.md) (`/hosts/{host}/metrics`, engine page charts) |
| Required by | [P12](PLAN-12-deployment-targets.md) (telemetry must survive all three deploy shapes), [P13](PLAN-13-hardening-and-docs.md) |
| Back-effect | [P9](PLAN-09-auto-tune.md): objectives like `tokens/s per W` become honest only once power is measured — re-verify live jobs against the new axes |

## Goal

Requirement 20: **real usage measured, not inferred** — per bridge, per GPU, per host — with the
honest caveats enforced by construction: one sampler per device (the arbiter), every series carrying
scope and source, and multi-axis headroom so the packer stops pretending VRAM is the only scarce thing.

## Scope

- **Bridge-side (§4.2, §9.3):** own CPU time and RSS, VRAM held, per-process SM utilisation where the
  driver permits (`GetProcessUtilization` else degrade to device-scope with the label changed), the
  engine's `/metrics` poll — **no device-wide NVML reads in a bridge** (§14: "fails review, not production" → make it a CI/review rule with a grep).
- **Arbiter-side, one reader per device (§9.3):** GPU power + cumulative energy (store raw joules,
  derive W server-side), clocks + throttle reasons, PCIe throughput + replays, NVLink per-link
  counters (read-clear aware), `dram_active` profiling metrics via the profiling module
  (`GetMemoryUtilization` never labelled as bandwidth), host memory PSI, CPU per-core time
  (`/proc/stat`, per-task), RAPL package/uncore power (no per-core power, label says so).
  Vendor access via `libloading` + sysfs; DCGM as optional extra source, never a dependency (§15).
- **Series schema (§9.3):** `{scope: process|device|link|host|socket, bridge?, device_uuid?, link?,
  source: nvml|amdgpu|sysfs|rapl|proc|engine_metric|log, value, unit, ts}` — UI legend always shows
  scope; device-scope series are never summed as if per-bridge (§14).
- **Volume & storage (§9.3):** 1 Hz device default (tunable), 10 Hz cheap process-scoped; arbiter ring
  buffer across short server outages; 1-minute means/min/max downsample; raw series into the same
  content-addressed artifact store as logs, referenced from the run record.
- **Multi-axis headroom (§9.3 consequence):** arbiter ledger per card gains `power_w` (cap − observed
  steady draw), `dram_util`, NUMA/PCIe locality cost, each measured-beats-estimated; `need` may state
  `power_w`/`dram_share`, else arbiter derives from history and marks the grant `derived` — an
  estimate never looks like a measurement.
- **Views (§8):** `/hosts/{host}/metrics` (device + host counters with throttle reasons, PCIe/NVLink,
  `dram_util`, RAPL); engine page shows own VRAM/CPU time **next to** device power/clocks with scope
  labels; the one-view question: `tokens/s` (log/`/metrics`) against `watts` and `dram_active` per `config_rev`.

## Not in this phase

- **Retention is decided *here*, not deferred (review B5):** Q15 (raw-series window vs. 1-minute
  aggregates forever) and Q11 (mirror-root count/media, paging on a failed `keep = true` hash check,
  logs **and** series) shape the storage this phase builds — record both into §15;
  [P13](PLAN-13-hardening-and-docs.md) only verifies them.
- Detecting foreign exclusive readers (`dcgm-exporter`, device plugin, Q14) beyond graceful degrade —
  decide here what v1 does, implement at most detection + degrade.

## Acceptance (§13 row M11)

A bridge page shows its own VRAM and CPU time next to device power, clocks and throttle reasons,
PCIe/NVLink throughput and host package power, each labelled with scope and source; a co-located pair
is refused or moved because of measured `dram_util`, not because of VRAM alone. Demo on a **real**
host (§13 note).

## Exit checklist

1. Two bridges on one card: device-scope series appear once (arbiter-published), never doubled/contradicted.
2. A power-capped run is explainable from throttle reasons + watts alone ("slow config" vs "capped host" distinguishable, §9.3 table).
3. Kill the arbiter mid-sample-window: ring buffer costs the outage no gap the UI renders as zero.
4. A `derived` grant visibly distinct from a measured one in UI + run record (§9.3).
5. `grep`-level CI rule: bridge crate contains no device-wide NVML symbol (§14).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q14** counter contention with `dcgm-exporter`/device plugin — detect & degrade vs refuse to sample.
- **Q15** series retention — **decide here** (it is this phase's storage layout): 1-min aggregates
  forever + raw for `keep = true`, or a shorter raw window (§9.3 "Volume").
- **Q11** artifact durability — **decide here** for series *and* logs (P13 verifies): mirror roots,
  media, who is paged when a `keep = true` hash check fails (§5.3).

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Multi-axis ledger | [P12](PLAN-12-deployment-targets.md) (placement behaves identically on all three shapes), [P9](PLAN-09-auto-tune.md) (power/energy objectives) |
| Series store + scope/source discipline | [P13](PLAN-13-hardening-and-docs.md) (retention, mirrors, docs) |
