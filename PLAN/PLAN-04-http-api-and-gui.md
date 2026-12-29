# PLAN-04 · HTTP API & GUI (M4)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P4** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M4 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §4.1, §4.6, §8, §10 (authoritative — wins over this file) |
| Order | previous → [PLAN-03 · Log extraction](PLAN-03-log-extraction.md) · next → [PLAN-05 · Engine definitions](PLAN-05-engine-definitions.md) |
| Depends on | [P1](PLAN-01-spike-and-config-store.md) (store/registry), [P2](PLAN-02-bridge-v1.md) (status frames, WAL), [P3](PLAN-03-log-extraction.md) (structured logs the views render) |
| Required by | [P5](PLAN-05-engine-definitions.md), [P6](PLAN-06-history-and-search.md), [P7](PLAN-07-allocator-gpu-cpu.md), [P8](PLAN-08-tool-registry-mcp.md) (the MCP facade wraps **this** API, §12), [P9](PLAN-09-auto-tune.md) (tune views), [P10](PLAN-10-multi-host-arbiter.md) (fleet UI), [P12](PLAN-12-deployment-targets.md) — everything user-facing after here |

## Goal

Stand up `lem-server` as the stateful control plane with the HTTP JSON API as **the only way in** (§4.1),
plus the static SPA (§8): every view linkable, every GUI action equal to an API call equal to a CLI
call. Introduce `lem-http` as the leaf transport crate and make the §4.6 layering real.

## Scope

- **`lem-http` crate joins the workspace (§4.6, §18):** routing, auth plumbing, serialisation, WebSocket
  framing, static UI — a handler decodes, calls exactly **one** `lem-core` entry point, encodes. No git,
  no fit math, no store calls in handlers. `axum`/`hyper`/`tower` banned outside it via scoped
  `deny.toml`; CI enforces (§14) — the only importer allowed is the new `lem-server` composition-root
  binary (§19.2). It **replaces the [P2](PLAN-02-bridge-v1.md) dev-only harness**
  (§15 *M2–M3 test transport*, review A1) endpoint-for-endpoint; the harness is deleted here, not kept
  as a fallback.
- **Server roles (§4.1):** registry (hosts/engines/models/run records), run/log store index (`redb`,
  §15), scheduler-lite stub (single host, explicit placement only until
  [P7](PLAN-07-allocator-gpu-cpu.md)), push-on-commit + pull-on-connect bundle delivery wired to the P2 transport.
- **API surface:** the §8 routes as JSON; `if_config_rev` / `if_definition_rev` optimistic concurrency
  on writes (§12.2 preview of the contract); plan/execute split for every mutating action already at
  core level (working agreements, §14) even before MCP exists. The API binds **loopback by default**
  with a configurable CIDR allowlist — tokens/roles arrive in [P8](PLAN-08-tool-registry-mcp.md); the
  interim posture (single trust domain, §2) is a documented choice, not an implication (review B4).
- **SPA (§8), core views:** `/` overview, `/engines`, `/engines/{id}` (header shows
  `name · definition · model`, §4.5), `/engines/{id}/live` (log tail + telemetry, follows a run, pause),
  `/engines/{id}/config` (form generated from the definition schema, env table, **pre-commit diff**),
  `/definitions` + `/definitions/{name}` (schema/probe/extraction with the §7 **preview pane**),
  engine state badges (`stopped`/`starting`/`ready`/`draining`/`crash-loop`/`unloaded`).
- **Applying config changes (§10):** hot-apply path (`actions.toml` reload) and restart-apply path with
  the confirm step showing the plan: drain time, reload cost, exact rollback (`git revert` + restart).
- **Drift surfaced (§10):** rendered-vs-sent argv/env mismatch as a visible `drift` event on the engine page.
- **Deep links (§8):** state in the URL, line number / byte offset / `ts=` anchors so "look at this
  error" is one paste. Live view shows the per-line timestamp-source indicator (`native` vs `ingest`).
- **`/engines/{id}/history` shell:** routes exist so [P6](PLAN-06-history-and-search.md) fills them;
  `GET /.well-known/lem-tools.json` starts serving the P1 registry rendering over HTTP.

## Not in this phase

- History graph/compare/search pages → [P6](PLAN-06-history-and-search.md). GPU views beyond a status
  line → [P7](PLAN-07-allocator-gpu-cpu.md). MCP tools, tokens, roles → [P8](PLAN-08-tool-registry-mcp.md).
- Multi-host UI (`/hosts/...`, `/search`) renders placeholders until [P10](PLAN-10-multi-host-arbiter.md)/[P11](PLAN-11-resource-telemetry.md).
- Auto-tune views → [P9](PLAN-09-auto-tune.md).

## Acceptance (§13 row M4)

Every view openable by URL and reproducible in a fresh browser. Demo against a **real** engine under
real load (§13 note).

## Exit checklist

1. GUI action == API call == CLI call for every mutation (no GUI-only, no CLI-only capability, §14).
2. A fresh browser pointed only at a deep link reproduces the exact view, including log anchors.
3. Handler audit: no domain crate imports a web framework; `cargo tree`-level check in CI (§4.6).
4. A deliberately diverged bridge cache shows up as `bridge_behind`/`bridge_ahead`, not silence (§4.4).
5. Restart-apply plan shows drain time + the exact `git revert` command before anything moves (§10, §14).
6. End-to-end ingest gate in CI: N bridges at the §4.2 5 MB/s budget reach the `redb` index path
   without loss — the bridge-side budget alone is not the system's (review C5).
7. The [P2](PLAN-02-bridge-v1.md) kill-server-5-min drill re-run against `lem-http` reproduces its
   result exactly — harness gone, contract kept (§15, review A1).
8. Server restart with an engine running: bridges reconnect, the fleet view rebuilds from status
   frames, the engine is undisturbed (ledger reconstruction itself is exercised from
   [P7](PLAN-07-allocator-gpu-cpu.md) on — §15 *Ledger continuity (v0)*, review B3).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- None of §16 blocks this phase; UI choices for **Q2** (definition review state) become visible here —
  record the decision in the phase file.

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| HTTP JSON API (the one door) | [P8](PLAN-08-tool-registry-mcp.md) (MCP facade + `lem` over HTTP), [P9](PLAN-09-auto-tune.md) (job control), [P12](PLAN-12-deployment-targets.md) |
| `lem-http` leaf + framework ban | every later crate (CI rule, §4.6) |
| SPA shell + route table | [P5](PLAN-05-engine-definitions.md), [P6](PLAN-06-history-and-search.md), [P7](PLAN-07-allocator-gpu-cpu.md), [P9](PLAN-09-auto-tune.md), [P11](PLAN-11-resource-telemetry.md) |
| Plan/execute + optimistic revision checks at core | [P8](PLAN-08-tool-registry-mcp.md) (review tokens), [P9](PLAN-09-auto-tune.md) (leases) |
