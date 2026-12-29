# PLAN-09 · Auto-tune jobs (M9)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P9** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M9 — [§13](PLAN.md#13-milestones) |
| Release train | **closes v0** (single host — §13, §13.1) |
| Spec | [PLAN.md](PLAN.md) §12.4, §4.10, §9 (fit checks it must respect), §8 (tune views) (authoritative — wins over this file) |
| Order | previous → [PLAN-08 · Tool registry & MCP](PLAN-08-tool-registry-mcp.md) · next → [PLAN-10 · Multi-host arbiter](PLAN-10-multi-host-arbiter.md) |
| Depends on | [P8](PLAN-08-tool-registry-mcp.md) (`tune.*` tool records, roles, budgets, `request.probe`), [P7](PLAN-07-allocator-gpu-cpu.md) (fit check refuses unplaceable spaces; refit during sweeps), [P3](PLAN-03-log-extraction.md) (objectives = declared `[metric.*]`/probe values; jobs pin the rule revision they scored with), [P5](PLAN-05-engine-definitions.md) (a real `tunable` surface on real engines), [P6](PLAN-06-history-and-search.md) (candidates are ordinary comparable runs), [P4](PLAN-04-http-api-and-gui.md) (`/engines/{id}/tune`, `/tune/{job_id}`) |
| Required by | [P13](PLAN-13-hardening-and-docs.md) (agent auth + budget hardening covers live tune jobs) |

## Goal

Requirement 13: auto-tuning that is **bounded and auditable** — the agent proposes, the **server
executes** the sweep as a job, each candidate is its own commit + run + number, and the winner
promotes through an ordinary config commit. "A machine-tuned production engine looks exactly like a
human-tuned one in history, diff included."

## Scope

- **Job engine (§12.4):** `tune.plan` (objective + space + budget; refused if it names anything not
  `tunable` or a combination §9 rejects) → `tune.start` (**lease** on the engine: one tuner at a time,
  second request gets the live job id) → per candidate: render → commit → run → measure → record →
  `tune.status` stream → `tune.report` (ranked, with confidence, evidence, promote command) →
  `tune.apply_best` (plain commit, `Lem-Actor: mcp:<actor>`).
- **Search space is data (§4.3):** `min`/`max`/`step`/`type` + `tunable = false` default for exe,
  paths, secrets, GPU requests; an agent cannot invent a flag the schema doesn't declare.
- **Request-scope sweeps (§4.10):** candidate values for `stdin_protocol`/`http_control`/`openai_body`
  are **set** by the job's own `request.probe`/benchmark traffic (manager-as-client) and confirmed from
  the engine's log; purely caller-supplied values stay measurement-only and the report says which of
  the two it got — observation vs applied action.
- **Guardrails, server-side (§12.4):** `max_candidates`, `wall_clock_budget_s`,
  `min_between_restarts_s`, `stop_on_error_events`, `max_concurrent_jobs` per agent+host,
  `refit_check_each_round`, `apply = "manual"` on production engines.
- **Anti-Goodhart (§12.4):** job pins and stores the extraction-spec revision (two jobs under
  different rules ⇒ **non-comparable**, never averaged); agents cannot edit `extract.toml` /
  `[metric.*]` / `probe.toml` of the engine they tune inside their own job; objective must be a
  declared metric, probe value, hardware counter or ratio (`tokens/s per W`) or the declarative
  `bench/` suite — no free-form "make it faster".
- **Noise floor measured:** current config re-run at job start and end; improvement below the span is
  reported as *no change*; report names host, GPU set, build sha256, `other_engines_running`, and what
  was not measured.
- **Tune views (§8):** `/engines/{id}/tune` (surface, objectives, budgets) and `/tune/{job_id}`
  (actor, candidates as links to their own runs, noise floor, one **promote** button).
- **`bench/` suite support (§12.4):** declarative workload/prompts/repeat/timeout in the repo, same
  shape as Strata's benchmark protocol.

## Not in this phase

- Cross-host sweeps or tuning `gpus`/`cpu` (unless Q6 decides yes) — jobs sweep args/env/request-scope
  on a placed bridge; placement itself belongs to [P7](PLAN-07-allocator-gpu-cpu.md)/[P10](PLAN-10-multi-host-arbiter.md).
- Multi-tuner coordination across hosts → naturally [P10](PLAN-10-multi-host-arbiter.md)-era; leases already key on bridge name (§4.5).

## Acceptance (§13 row M9)

A tuner lifts decode tok/s ≥ 10 % on a dev engine inside a stated budget, each candidate a committed
run; a second concurrent tuner is refused with the live job id; `mode` is swept by requests the
manager itself sent where delivery allows, and reported as measured-only where it does not (§4.10).
Demo against a **real** engine (§13 note).

## Exit checklist

1. A completed job's whole candidate ladder readable in the GUI as ordinary runs/commits (§12.4.3).
2. Lease contention scripted: second `tune.start` → refused, live job id returned.
3. Budget breach mid-job: job stops itself, partial report still honest (§12.4 guardrails).
4. A candidate that OOMs ends the **branch**, not the afternoon (`stop_on_error_events` via P3 error events).
5. `apply_best` on a `apply = "manual"` engine ends at a proposed commit needing a human promote (§12.4).
6. Report demonstrates the noise floor with a real no-change verdict for a within-noise candidate.
7. **v0 train close-out** (decided 2026-12-29): the single-host demo plus a docs/install quick-pass
   for the `lem up` shape run here; fleet-only items (host certs, multi-host chaos, mirror policy)
   are explicitly deferred to [P12](PLAN-12-deployment-targets.md)/[P13](PLAN-13-hardening-and-docs.md).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q6** tuner reach (may a job change `gpus`/`cpu`/model?).
- **Q20** probe traffic accounting — decided at [P8](PLAN-08-tool-registry-mcp.md); re-verify it holds under sweep volume.
- **Q19** if the write path was built: sweeps over `stdin_protocol` engines; else record the v1 posture.

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Leases + budgets interacting with placement | [P10](PLAN-10-multi-host-arbiter.md) (a lease must survive arbiter restarts; §9.1 "the lease wins, the other bridge plans elsewhere") |
| `bench/` suites, objectives | [P11](PLAN-11-resource-telemetry.md) (ratios like tokens/s per W become real once power is measured), [P13](PLAN-13-hardening-and-docs.md) |
