# PLAN-01 · Spike & config store (M0 + M1)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P1** of [P1…P13](PLAN.md#131-phase-plan) |
| Status | **P1 CLOSED 2026-12-30** — M0 + M1 implemented and verified; spike lifted per §19.3 (`ba5cffe`), three review rounds landed fixes (`0b95990`, `1caf4b8`, `6cbf99c`, `3c99cdc`, `aecebad`; final confirmations 2026-12-30). `verify.sh` now runs **22 checks incl. `cargo deny check` green**, two-door identity (normalized-key contract, §12.5), error-door E2E exit codes, secret-leak guards w/ active git-history control, rollback drill. §17 gate (“pleasant to read”) = human sign-off pending. |
| Milestones | M0 (spike) + M1 (config store) — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §4.3–§4.5, §5, §6, §17, §18 (authoritative — wins over this file) |
| Order | first phase · next → [PLAN-02 · Bridge v1](PLAN-02-bridge-v1.md) |
| Depends on | — (this is the root phase) |
| Required by | [P2](PLAN-02-bridge-v1.md) (store, definitions), [P3](PLAN-03-log-extraction.md) (spec loading, run records), [P8](PLAN-08-tool-registry-mcp.md) (registry seed `interface/tools.json`) — transitively every later phase |

## Goal

Prove the two load-bearing claims of the whole plan with the smallest tree that is not scaffolding
([§18](PLAN.md#18-appendix--m0-spike-layout)), then harden the spike's git half into the real config
store (M1): *a run is attributable to a committed config*, and *one registry serves both doors*.

## Scope

**M0 — spike ([§17](PLAN.md#17-first-concrete-step)):**

- Cargo workspace per §18: `lem` (CLI + `lem mcp` stdio shim), `lem-bridge`, `lem-registry`, `lem-store`,
  `lem-proto` (shared wire types, zero logic — §19); musl targets; `deny.toml` banning backtracking
  regex engines (§7, §15). No `lem-http`, no `lem-arbiter` yet. Lives in this repo at `m0-spike/`;
  the M1 half lifts the crates into the workspace (`git mv`, §19.3), fixtures go to `tests/fixtures/`,
  and the last commit of P1 deletes the spike tree.
- Bridge-shaped line reader over a **real** Strata log: `seq` + `ingest_ts` + `ts_native` + `ts_source`
  per §6; `\r` rewrites collapse into `update` events with one `seq`; a 60 s silence emits a gap marker;
  line-length cap with `[truncated N bytes]`.
- One `definition.toml` + `extract.toml` pair describing that engine: mixed timestamp formats,
  OOM wording, a VRAM metric — detected **purely from the spec file**, no parsing code per engine.
- Bundle to a named bridge (`qwen4-eval`), persist it in `bridge-state/`, kill the server, restart the
  bridge, engine returns from the cached copy (§4.4 boot policy).
- Two bridge instances `qwen4-eval-a` / `qwen4-eval-b` — same definition, same model — with no collision
  in store path, index, WAL or status (§4.5 multiplicity).
- Registry seed (§12.5): `engines.list`, `config.get`, `logs.search` rendered twice — CLI +
  `interface/tools.json` and MCP `tools/list` — from one table; both doors answer the same real
  question about the same run identically.

**M1 — config store:**

- Git store layout per §5 (`definitions/`, `bridges/<name>/desired.toml`, `history/`, `artifacts/`,
  `notes/`, `interface/tools.json`); nested `store/`, `artifacts/`, `bridge-state/` stay git-ignored in
  the source repo.
- Commit-on-change (§5.1): every mutation is one commit with `engine_id` (the bridge name), actor,
  reason, `Lem-Revision: <16 hex>`; definition edits get `Lem-Definition: <name>@<rev>`; run-open and
  run-close records append `history/index.jsonl` binding `run_id ↔ config_rev ↔ definition_rev ↔ … sha256`.
- Secrets as references only (`secret:` / `env_file:`), never plaintext in git (§5.1, §4.4).
- Content-addressed artifact dir referenced from git by sha256 — no log blobs (§5.3, §15).
- Revision ids, and revert as the rollback primitive (`git revert`, no history rewrite).

## Not in this phase

- The extraction **engine** (§7 full vocabulary, preview, re-parse) → [P3](PLAN-03-log-extraction.md);
  here only timestamp/level/metric recognition enough for the spike's checks.
- Any HTTP server, WebSocket, `lem-http` crate → [P4](PLAN-04-http-api-and-gui.md).
- Supervision beyond "restart the engine once from the cached bundle" → [P2](PLAN-02-bridge-v1.md).
- UI, allocator, arbiter, telemetry, tuning — later phases per [§13.1](PLAN.md#131-phase-plan).

## Acceptance (verbatim targets: §13 rows M0 + M1)

- M0: every line has `seq` + `ingest_ts`; native timestamps detected purely from a spec file; run record
  commit links log ↔ config_rev ↔ definition_rev; 400 `\r` updates → one `seq` with `update` events;
  `qwen4-eval-a` and `qwen4-eval-b` side by side with no path, index or status collision.
- M1: edit 3 args + 2 env vars + 1 extraction rule; `git log` explains each change.
- Plus the §17 gate: *"If step 6's output is pleasant to read afterwards, the rest of the plan is worth
  building."*

## Exit checklist

1. ✅ §17 steps 1–7 all demonstrated on a real engine, not a mock (§13 note). *(real 3961-line Strata log, M0 progress record)*
2. ✅ `cargo deny check` green (no backtracking regex, §15). *(cargo-deny 0.22.3 installed; verify runs it in-gate)*
3. ✅ `lem tools list --json`, `tools.json` and MCP `tools/list` are byte-identical (§12.5 contract, from day one). *(MCP renders all 8 record fields; identity over key-normalization — the only dialect transform is `input_schema`→`inputSchema`)*
4. ✅ Kill-server-restart-bridge drill leaves the engine running from `bundle.json`. *(verify offline check + WAL/hash cross-match)*
5. ⏸ `git log --stat` on the store reads as a change history a human would sign off on. *(owner gate open; commits carry actor/reason/Lem-* trailers per §5.1)*

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q5** naming — **decided 2026-12-29: `lem` stays** (§16); recorded here so the phase does not re-open it.
- **Q2** definition governance: plain commit vs. a `review` state before bridges receive a definition —
  touches M1's commit rules.
- **Q19** `stdin_protocol` posture: this phase ships declare-and-record only (decision can stay open).

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| `lem-store` + git layout + commit rules | [P2](PLAN-02-bridge-v1.md), [P4](PLAN-04-http-api-and-gui.md), [P6](PLAN-06-history-and-search.md), [P10](PLAN-10-multi-host-arbiter.md) (sole-git-writer rule) |
| `lem-registry` + `interface/tools.json` | [P8](PLAN-08-tool-registry-mcp.md) (full surface), [P4](PLAN-04-http-api-and-gui.md) (OpenAPI later) |
| Line reader + §6 ingest ordering | [P2](PLAN-02-bridge-v1.md) (WAL, replay), [P3](PLAN-03-log-extraction.md) (extraction hooks in) |
| `qwen4-eval-a/b` duplicate fixture | every phase that could break §4.5 multiplicity |
