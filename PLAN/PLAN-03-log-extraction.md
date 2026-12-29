# PLAN-03 · Log & metric extraction (M3)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P3** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M3 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §6, §7, §4.10 (authoritative — wins over this file) |
| Order | previous → [PLAN-02 · Bridge v1](PLAN-02-bridge-v1.md) · next → [PLAN-04 · HTTP API & GUI](PLAN-04-http-api-and-gui.md) |
| Depends on | [P1](PLAN-01-spike-and-config-store.md) (extract.toml in the store, raw always kept, run records), [P2](PLAN-02-bridge-v1.md) (the ingest hot path this plugs into) |
| Required by | [P4](PLAN-04-http-api-and-gui.md) (ts-source indicator, structured live view), [P6](PLAN-06-history-and-search.md) (search over extracted events), [P8](PLAN-08-tool-registry-mcp.md) (§12.3 structured answers), [P9](PLAN-09-auto-tune.md) (objectives are declared `[metric.*]`), [P11](PLAN-11-resource-telemetry.md) (hardware series live beside §7 metrics) |

## Goal

Make requirements 10 + 11 real: **everything extracted from engine logs is configured, not coded.**
Ship the full §7 rule vocabulary, executed cheaply per line by the bridge and re-evaluated by the
server on re-parse — plus the authoring affordance (preview, replay-and-diff) that makes "no code"
tolerable in practice.

## Scope

- **Day one — the split spike (review A2):** verify `regex-lite`'s capture-group support against the
  pinned version and pin the **bridge/server rule-block split** — candidate: bridge = `[timestamp]`
  detection, `[level]`, `[error]`, `[noise]`, `[redact]`; server = `[field]`, `[metric]`, `[event]`,
  `observed_as` capture. The outcome goes into §7 (the split table) and §15 (regex-engine row)
  **before** the engine work: today §7's “cheap subset” in the bridge and §13-M7's bridge-side
  `model_loaded` capture are only compatible by accident. If regex-lite cannot capture, either move
  the block server-side or ship full `regex` in the bridge and re-measure the §4.2 `< 15 MB` budget.
- **Rule engine (§7):** `[timestamp]`, `[level]` (+ `value_map`), `[field]` (regex groups, `key_value`,
  `json_path`), `[error]` (`any_of`/`unless`/`require_level`/`sticky_s` traceback folding), `[event]`,
  `[metric]` (regex capture + `metrics_format = "prometheus"` with `select`), `[noise]`
  (`dedupe_prefix`, `collapse_within_s`, `sample_every_n`), `[redact]` (applied before forwarding and
  committing), `[multiline]` (`continue_when`, `max_lines`).
- **Pattern safety (§7, §14, §15):** finite-automata engines only (`regex` server / `regex-lite`
  bridge, enforced by `cargo-deny`); per-rule `size_limit` on compiled size; §6 line-length cap;
  `earliest(true)` for iterator calls. A rule over a limit is **refused at commit with the number that
  broke**.
- **Coverage floor:** unmatched lines stay stored, timestamped, searchable, counted — extraction can
  never lose a line.
- **Dual evaluation:** the same spec runs in the bridge (cheap subset per line) and on the server for
  full re-parse; re-parse is an explicit operation whose new rules are recorded, with `definition_rev`
  per run making "was that true, or just an older regex?" answerable (§5.2).
- **Replay-and-diff:** on commit, replay the new spec against the last run's stored raw lines and show
  before/after — a regex change gets reviewed like a code change without being code (§7).
- **Preview as a command now, in the GUI later:** `lem` preview (paste lines / capture N lines from the
  running engine, show parse per line); the GUI preview pane ships with
  [P4](PLAN-04-http-api-and-gui.md).
- **Observed runtime params (§4.10):** per-request values the engine reports itself (e.g.
  `[bridge] gen mode=…` via `[event.req]`) become events and land in the run record's
  `observed_runtime_params`; missing/unexpected ⇒ `runtime_param_unobserved`, never a silent default.

## Not in this phase

- GUI preview pane, log viewer with ts-source badge → [P4](PLAN-04-http-api-and-gui.md).
- Search/compare surfaces over the events → [P6](PLAN-06-history-and-search.md).
- `request.probe` / setting request-scope values → [P8](PLAN-08-tool-registry-mcp.md) / [P9](PLAN-09-auto-tune.md) (this phase only *observes* them).
- Hardware series (those are §9.3 samples with `source`, not log rules) → [P11](PLAN-11-resource-telemetry.md).

## Acceptance (§13 row M3)

A new `error.oom` regex is authored, previewed, committed and re-run over a past run **without touching
bridge code**; a per-request `mode=` field is extracted as an event and lands in the run record's
observed runtime params (§4.10). Demo against a **real** engine (§13 note).

## Exit checklist

1. Re-parse an old run with a new rule: before/after diff shown; raw bytes provably untouched (§5.2).
2. A pathological regex (catastrophic backtracking shape) is refused at commit, naming the size number.
3. `cargo deny` still green in both bridge and server trees (§14 no-backtracking rule).
4. A run whose engine prints nothing parseable still yields a full timestamped searchable log (coverage floor).
5. Redaction verified end-to-end: a planted secret appears in no artifact, no status frame, no preview (§4.4).
6. The A2 split table + the §15 row are committed **before** the rest of the phase lands, and
   `model_loaded` capture works wherever the split assigns it to the bridge (§13-M7 dependency).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q1** extraction grammar size: fixed §7 vocabulary vs. small condition expressions — decide with
  the first real "I wish I could say `when level == 'warn' and seconds > 60`" and record the answer here.

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Structured events/metrics in JSONL + index | [P6](PLAN-06-history-and-search.md) (search, compare), [P8](PLAN-08-tool-registry-mcp.md) (`logs.search`, `metrics.get`), [P12](PLAN-12-deployment-targets.md) (probe/readiness facts) |
| Replay-and-diff machinery | [P9](PLAN-09-auto-tune.md) (jobs pin the extraction revision they scored with) |
| `[event.req]` → `observed_runtime_params` | [P7](PLAN-07-allocator-gpu-cpu.md) (per-`mode` observed VRAM peaks), [P9](PLAN-09-auto-tune.md) (measured-vs-applied honesty) |
