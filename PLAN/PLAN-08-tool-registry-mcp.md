# PLAN-08 · Tool registry & MCP facade (M8)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P8** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M8 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §12, §12.5, §4.10 (set-as-client path), §14 (authoritative — wins over this file) |
| Order | previous → [PLAN-07 · Allocator](PLAN-07-allocator-gpu-cpu.md) · next → [PLAN-09 · Auto-tune](PLAN-09-auto-tune.md) |
| Depends on | [P1](PLAN-01-spike-and-config-store.md) (registry seed + the byte-identity test from day one), [P4](PLAN-04-http-api-and-gui.md) (the HTTP API this facade wraps — MCP never becomes a second implementation), [P5](PLAN-05-engine-definitions.md) + [P6](PLAN-06-history-and-search.md) (**hard for acceptance**: "why did it crash this morning?" needs real engines and real history to answer) |
| Required by | [P9](PLAN-09-auto-tune.md) (tune tools live on this surface; roles/budgets exist before sweeps run) |

## Goal

Requirements 12–14: every capability reachable through **three equivalent doors** (GUI, CLI, MCP) over
**one** API, with one registry table as the single source of truth, named actors, scoped tokens, and
the plan/execute contract hardened into a machine-trustable interface.

## Scope

- **Tool registry to full surface (§12.2):** Read (`hosts.list` … `metrics.get`, `metrics.host`),
  Plan (`config.plan`, `restart.plan`, `load.plan`, `unload.plan`, `tune.plan`), Apply (token +
  `if_config_rev`/`if_definition_rev` required; stale token refused, never retried blindly), Evidence
  (`run.evidence`, `compare.revs`), Probe (`request.probe` — §4.10: the manager sets a request-scope
  value by *being the client*; counted against budgets, attributed, recorded as a run with observed params).
  (`tune.*` tools register here as records; their engine ships in [P9](PLAN-09-auto-tune.md).)
- **Every door renders the same record (§12.5):** CLI subcommand + help, MCP `tools/list`,
  `interface/tools.json` in the store, OpenAPI, `AGENTS.md`/`TOOLS.md`, generated wrappers
  `<install>/share/lem/tools/<name>`, optional skill folders; install layout with
  `$HOME/.local` / `/opt/lem` prefixes. **CI regenerates and fails unless all renderings are
  byte-identical** (§14 working agreement).
- **MCP facade (§12.1):** streamable HTTP with scoped bearer tokens + stdio one-shot (`lem mcp` stays a
  subcommand, not a fourth binary, §15); roles `observer → tuner → operator`, default `tuner`;
  `Lem-Actor: mcp:<actor>` + job id in every commit and event (§12.1, §14).
- **Resources mirror the URLs 1:1 (§12.2)** (`engine://<id>/config` … `host://<host>/gpus`) — a deep
  link and a resource resolve to the same object (extends §8 routes from P4/P6).
- **Prompts:** `diagnose-crash`, `explain-slowdown`, `shrink-to-fit-gpu`, `compare-two-revisions` —
  each injecting the relevant resources (§12.2).
- **The blind-call contract (§12.5):** `--json`/NDJSON everywhere, stable exit codes `0/2/3/4/5/6`,
  error records with machine-usable `hint`, `--idempotency-key` on mutations, `--cursor` pagination,
  `lem info --json` (role, budget, `manifest_hash`), `lem agent bootstrap`, `/.well-known/lem-tools.json`
  completed, shell completions.
- **Auth plumbing (§12.1, §4.6):** token issuance/scoping in `lem-http` framing, role checks in
  `lem-core`; an agent token can do nothing a human couldn't allow (§14).

## Not in this phase

- The tune **job engine** (leases, budgets, sweeps, reports) → [P9](PLAN-09-auto-tune.md); here only
  tool records + role/budget plumbing that P9 hooks into.
- `stdin_protocol` write path (§4.10) unless Q19 was decided yes — default posture here: observe-only
  stays, `request.probe` covers `openai_body`/`http_control` set paths.
- Host enrolment certificates → [P12](PLAN-12-deployment-targets.md) (this phase's tokens are user/agent tokens).

## Acceptance (§13 row M8)

An agent answers "why did it crash this morning?" with `lem` alone **and** again over MCP;
`tools.json` and `tools/list` are byte-identical; every write it made is a commit with its actor id.
Demo against a **real** engine (§13 note) — P5 engines, P6 history.

## Exit checklist

1. Same question through both doors → same structured answer with working `run_id`/`config_rev`/
   `definition_rev` deep links (§12.3).
2. Byte-identity CI test green for CLI help / `tools.json` / MCP / OpenAPI (§12.5).
3. `if_config_rev` race: two concurrent writers, one gets exit `3` + `stale_review` with a re-plan hint (§12.5).
4. `--idempotency-key` retry cannot double-restart an engine (§12.5).
5. `manifest_hash` mismatch between pinned client and server is a loud error, not a missing tool (§12.5).
6. A `tuner`-role token refused on `operator`-only writes and vice versa, with the refusal naming the policy (§12.1).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q7** tool folder for sandboxes (`$HOME/.local/share/lem` vs `/opt/lem` vs read-only mount).
- **Q19** `stdin_protocol` write path — decide now or record "declare-and-record only" for v1.
- **Q20** probe traffic accounting (`request.probe` counted as real traffic or tagged separately).

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Roles, scoped tokens, budgets, actor audit | [P9](PLAN-09-auto-tune.md) (tuner guardrails), [P13](PLAN-13-hardening-and-docs.md) (auth hardening) |
| Plan/execute + review tokens as tool semantics | [P9](PLAN-09-auto-tune.md) (`tune.apply_best` promote) |
| `request.probe` set-as-client path | [P9](PLAN-09-auto-tune.md) (request-scope sweeps) |
