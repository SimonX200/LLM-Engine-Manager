# PLAN-05 · Engine definitions (M5)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P5** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M5 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §4.3, §4.10, §11 (authoritative — wins over this file) |
| Order | previous → [PLAN-04 · HTTP API & GUI](PLAN-04-http-api-and-gui.md) · next → [PLAN-06 · History & search](PLAN-06-history-and-search.md) · **parallelizable with [P6](PLAN-06-history-and-search.md) / [P7](PLAN-07-allocator-gpu-cpu.md)** |
| Depends on | [P2](PLAN-02-bridge-v1.md) (something that can run an engine from a bundle), [P3](PLAN-03-log-extraction.md) (extraction vocabulary to write), [P4](PLAN-04-http-api-and-gui.md) (definition editor + preview to author with) — Strata already exists as the P1 fixture |
| Required by | [P8](PLAN-08-tool-registry-mcp.md) (M8 acceptance asks real questions about real engines), [P9](PLAN-09-auto-tune.md) (tunes a real engine; `tunable` surface comes from these schemas), [P13](PLAN-13-hardening-and-docs.md) (docs examples) |

## Goal

Prove the central claim — **"no code per engine"** — on more than one engine: ship definitions for
Strata, llama.cpp, vLLM and a generic `exec`, all through the same GUI, with **zero commits touching
`src/`**. This phase is the honest test of §4.3's schema and §11's escape hatches.

## Scope

- **llama.cpp definition:** argv/env schema from `--help` (context, threads, GPU layers, flash
  attention…), `probe.toml` against its HTTP health/metrics, `extract.toml` for its log shapes,
  `actions.toml` load/unload where the server build allows, `metrics_format = "prometheus"`.
- **vLLM definition:** startup flags (incl. speculation set at engine start, §4.10 table),
  OpenAI-compatible probe, Python-flavoured log shapes (`[event]`/`[error]` rules), `hot` where real.
- **Generic `exec` definition:** "needs only a command line plus a schema" (§13) — the schema form of
  "anything you can spell in the template grammar" (§11); becomes the template every future engine starts from.
- **Capability flags asserted, not assumed (§4.3):** `supports_load`, `supports_unload`, `hot_args`,
  `multi_gpu`, `metrics_format`, `log_format`; probes verify at startup and report
  `capability_mismatch` instead of the UI offering a dead button.
- **Request-scope declarations (§4.10):** per engine, `[[schema.request]]` entries with the honest
  `delivery` (`openai_body`, `http_control`, `caller_supplied`, `env_restart`, `delegate`) — declare
  and record; the *set* paths light up with [P8](PLAN-08-tool-registry-mcp.md)/[P9](PLAN-09-auto-tune.md).
- **`tunable`/`min`/`max`/`step` filled in (§4.3)** where sensible — this is the search space
  [P9](PLAN-09-auto-tune.md) will later be bounded by; defaults stay `tunable = false`.
- **Template grammar stress test (§11):** repeated flags, `{{ each args }}`, `env_file`/`write_file`
  steps — all four engines render inside the one grammar; anything outside it is refused at commit.
- **CI "no engine code" rule (§11):** grep for known engine identifiers over `src/` fails the build;
  every engine-specific fixture in tests lives in `definitions/`.
- **`docs/UNSUPPORTED.md` (§11):** anything the grammar genuinely cannot express is recorded there
  with the reason, not paid for with a plugin API.

## Not in this phase

- Tuning against these engines → [P9](PLAN-09-auto-tune.md). Per-request *setting* via `request.probe`
  → [P8](PLAN-08-tool-registry-mcp.md). Multi-GPU/spanning `count = 2` behaviour →
  [P7](PLAN-07-allocator-gpu-cpu.md) (definitions may declare `multi_gpu`; placement is P7's).

## Acceptance (§13 row M5)

One GUI, four engines, **zero commits touching `src/`**; `exec` needs only a command line plus a
schema. Demo against a **real** engine under real load (§13 note).

## Exit checklist

1. All four engines running simultaneously on one server, distinct bridge names, shared UI (§4.5).
2. `git log --oneline -- src/` empty for the whole phase's branch range — the "no code" claim as a diff, not a claim.
3. At least one deliberate out-of-schema attempt (unknown value, path escaping roots) refused at commit (§4.4, §4.10).
4. `capability_mismatch` demonstrated on an engine whose flag lies (e.g. no unload endpoint).
5. UNSUPPORTED.md exists with at least one honest entry or one honest "nothing yet".

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q3** hot reload reach — now answerable per engine, from the definitions themselves.
- **Q4** model files (manage weights vs. reference paths) — the four engines make the pressure concrete.
- **Q19** `stdin_protocol` — if any target engine needs a written control line, this phase records the
  demand; the build decision belongs to [P8](PLAN-08-tool-registry-mcp.md)/[P9](PLAN-09-auto-tune.md).

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Four production definitions + schemas | [P9](PLAN-09-auto-tune.md) (tune surface), [P13](PLAN-13-hardening-and-docs.md) (docs, examples) |
| Generic `exec` definition | every later engine; a regression fixture for §11 |
| Per-engine `delivery`/`observed_as` table | [P8](PLAN-08-tool-registry-mcp.md) (`request.probe`), [P9](PLAN-09-auto-tune.md) (measured-vs-applied reporting) |
| "Zero `src/` commits" CI gate | permanent (§11) |
