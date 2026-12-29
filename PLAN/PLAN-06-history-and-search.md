# PLAN-06 · History, diff & search (M6)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P6** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M6 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §5, §8, §12.3 (authoritative — wins over this file) |
| Order | previous → [PLAN-05 · Engine definitions](PLAN-05-engine-definitions.md) · next → [PLAN-07 · Allocator](PLAN-07-allocator-gpu-cpu.md) · **parallelizable with [P5](PLAN-05-engine-definitions.md) / [P7](PLAN-07-allocator-gpu-cpu.md)** |
| Depends on | [P1](PLAN-01-spike-and-config-store.md) (commits, `index.jsonl`, run records — the data this phase surfaces), [P3](PLAN-03-log-extraction.md) (events/metrics to search over), [P4](PLAN-04-http-api-and-gui.md) (route shell, live view to compare against) |
| Required by | [P8](PLAN-08-tool-registry-mcp.md) (`logs.search`, `runs.list`, `compare.revs` and the "why did it crash this morning?" acceptance), [P9](PLAN-09-auto-tune.md) (candidate runs must be comparable and linkable), [P13](PLAN-13-hardening-and-docs.md) (retention must not break these views) |

## Goal

Make requirements 4 + 5 operational: history is **browsable** — revisions, diffs, run timelines, log
search across runs, side-by-side compare — and every answer is a deep link someone can click open.

## Scope

- **Revision graph & diff (`/engines/{id}/history[/{rev}]`):** walk `Lem-Revision`/`Lem-Definition`
  chains (§5.1), show per-revision diff of args/env/extraction rules, mark the run boundary each
  revision produced; definition commits annotated with "engines that must be re-pushed/restarted" (§5.1).
- **Run timeline:** runs per bridge with state, exit code, crash class, GPUs, `config_rev` +
  `definition_rev` + `runtime_params` / `observed_runtime_params` (§4.10) in the run header.
- **Log viewer completion (`/engines/{id}/runs/{run_id}`, `/search?q=`):** full-text + field search
  across runs and bridges (server index over the P3 events, offsets per run, §5.3), jump-to-run,
  per-line `ts_source` indicator carried over from the live view, anchors (`line=`, `off=`, `ts=`) per §8.
- **Compare (`/engines/{id}/compare?from=&to=`):** two revisions or runs side by side — config diff,
  log evidence, metrics overlay. This is the same view shape
  [P8](PLAN-08-tool-registry-mcp.md)'s `compare.revs` and [P9](PLAN-09-auto-tune.md)'s report will reuse (§12.2).
- **Notes surface (`bridges/<name>/notes/`, §5):** "this revision is the good one" — operator findings
  rendered in the graph as first-class markers.
- **Artifact integrity in the UI:** a run whose artifact is missing shows `artifact_missing`, never an
  empty log (§5.3); sha256 of the artifact displayed on the run page.
- **Re-render affordance:** "re-parse this run with current rules" as an explicit action using the P3
  replay, recorded as a re-parse (never rewriting the original, §5.2, §14).

## Not in this phase

- MCP exposure of search/compare → [P8](PLAN-08-tool-registry-mcp.md). Retention/GC policy and mirrors →
  [P13](PLAN-13-hardening-and-docs.md) (the *view* of a missing artifact is here; the GC that causes it is there).
- Metric series beyond what P3 extracted (hardware counters) → [P11](PLAN-11-resource-telemetry.md).

## Acceptance (§13 row M6)

Answer **"which revision first showed the OOM, and what changed since the last one that did not?"**
in the GUI, in minutes, using search + the revision graph — every step a deep link. Demo data: a
**real** engine actually OOMing (§13 note).

## Exit checklist

1. The acceptance question answered live; each cited object (run, rev, line) reachable by URL in a fresh browser (§8).
2. Searching a term across all four P5 engines' logs returns attributed, deduped hits (`engine_id` = bridge name, §4.5).
3. A renamed bridge still resolves old links and old run records keep the name they ran under (§4.5 rename).
4. Re-parse is visibly non-destructive: original records intact, re-parse marked with the new `definition_rev` (§5.2).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q9** rename policy (aliases forever vs. grace period) — the history UI makes the cost of each answer concrete.

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Search/compare index API + views | [P8](PLAN-08-tool-registry-mcp.md) (`logs.search`, `compare.revs`, `run.evidence`), [P9](PLAN-09-auto-tune.md) (report links candidates) |
| Revision graph primitives | [P9](PLAN-09-auto-tune.md) (tune view shows candidates as commits), [P13](PLAN-13-hardening-and-docs.md) |
| `artifact_missing` handling | [P13](PLAN-13-hardening-and-docs.md) (mirror/retention policy) |
