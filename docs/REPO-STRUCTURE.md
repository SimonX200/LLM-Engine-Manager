# Repository Structure

This file is the **guide**; [PLAN/PLAN.md §19](../PLAN/PLAN.md#19-appendix--repo--binary-layout) is
the **norm**. On any conflict, §19 wins — fix this file, not reality.

Status: **P1 (M0+M1) closed 2026-12-29** — the workspace is real (§1 below). Everything marked
*(from MX)* lands with the phase named in [§13.1](../PLAN/PLAN.md#131-phase-plan); the M0 spike tree
([§18](../PLAN/PLAN.md#18-appendix--m0-spike-layout)) was lifted into `crates/` during Phase 1
([PLAN-01](../PLAN/PLAN-01-spike-and-config-store.md), `ba5cffe`) and is gone.

## 1. Today (what actually exists)

P1 is closed: `cargo build --workspace` is green, unit tests pass, and `./verify.sh` runs all 12
acceptance checks. Runtime state (`store/`, `artifacts/`, `bridge-state/`, `target/`) is created at
the root by verify.sh and git-ignored (§19.4).

```
LLM-Engine-Manager/
├── Cargo.toml / Cargo.lock   one workspace, members = ["crates/*"] (§15)
├── rust-toolchain.toml       pinned toolchain channel
├── deny.toml                 cargo-deny: no backtracking regex (§7/§15), web frameworks banned (§4.6)
├── .cargo/config.toml        musl linker flags (§15)
├── verify.sh                 P1 acceptance gate — 12 checks, run from the repo root
├── crates/                   the §4.6 layering — the §19.2 seed, see the table in §3 below
│   ├── lem/                  CLI + `lem mcp` stdio shim (§12.5, §15)
│   ├── lem-bridge/           line reader, §6 ingest ordering, bundle cache, spawn (§4.2)
│   ├── lem-registry/         one tool table → CLI help, tools.json, MCP tools/list (§12.5)
│   ├── lem-store/            git store + content-addressed artifacts (§5)
│   └── lem-proto/            shared wire types, zero logic (§19)
├── definitions/              engine definition seeds (§4.3): one directory per engine
│                            (definition.toml + extract.toml) — the only legal home of
│                            engine-specific definition fixtures (§11)
├── tests/fixtures/           captured LOG fixtures for tests: strata-mixed.log,
│                            cr-progress.log, no-timestamps.log, spec-samples.log, …
├── README.md                 entry point for humans
├── AGENTS.md                 working rules for agents/contributors (+ .progress/ protocol)
├── LICENSE                   MIT
├── docs/                     this folder (user docs grow here from M13, §19.1)
│   └── REPO-STRUCTURE.md
├── .progress/                local-only agent coordination — gitignored except .gitkeep (see AGENTS.md)
└── PLAN/
    ├── PLAN.md               the spec: requirements, design, milestones, §19 layout
    ├── PLAN-01…13.md         one phase file each, linked to and from PLAN.md
    └── PLAN-REVIEW-*.md
```

## 2. Target tree (from M0 on — the §19.1 map)

```
LLM-Engine-Manager/
├── Cargo.toml               # one workspace, members = ["crates/*"], musl release targets (§15)
├── deny.toml                # per-crate scoping: no backtracking regex (§7), web frameworks
│                            #   banned outside lem-http (§4.6)
├── .cargo/config.toml       # musl linker flags
├── rust-toolchain.toml
├── crates/                  # the §4.6 layering — see table in §3 below
├── ui/                      # SPA sources (§8); build output embedded into lem-server.
│                            #   There is no separate web server, anywhere, ever (§4.1)
├── definitions/             # production engine definitions (§4.3): strata, llama.cpp, vLLM, exec
│                            #   (from M5) — and the ONLY legal home of engine-specific test
│                            #   fixtures: the §11 CI grep forbids engine names in crates/
├── bench/                   # declarative benchmark suites (§12.4, from M9)
├── tests/                   # cross-crate integration tests against real binaries
│   ├── harness/             #   dev-only loopback server standing in for the real one in M2–M3
│   │                        #   (§15 "M2–M3 test transport"); deleted when lem-http lands (M4)
│   └── fixtures/            #   log fixtures: strata-mixed.log, no-timestamps.log, … (§18/§6)
├── docs/                    # this folder; UNSUPPORTED.md arrives with M13 (§11)
├── .github/workflows/       # the §14 working agreements AS CI: engine-name grep, cargo-deny,
│                            #   byte-identical tool renderings, bridge size, ≤30-min install timer
└── PLAN/                    # the spec (see §1 above)
```

## 3. Crates → binaries (§19.2)

Five `[[bin]]`s, six libraries. A crate's *phase* is when it joins — not when it changes meaning.

| `[[bin]]` | Crate | What it is | From |
| --- | --- | --- | --- |
| `lem` | `crates/lem` | CLI, `lem mcp` (stdio), `lem up` (single-box) | M0 |
| `lem-bridge` | `crates/lem-bridge` | the per-engine bridge (§4.2) | M0 |
| `lem-server` | `crates/lem-server` | composition root: `main()` wires `lem-http` + `lem-core` + stores — **logic here is forbidden**; it is the only legal importer of `lem-http` | M4 |
| `lem-node` | `crates/lem-node` | node agent: hosts the `lem-arbiter` *lib*, supervises bridge children, speaks §4.8 registration | M10 |
| `lem-operator` | `crates/lem-operator` | renders cluster objects from the git store (§4.8); the **only** component that ever touches a kube API | M12 |

Libraries: `lem-core` (domain), `lem-store` (git + artifacts), `lem-registry` (tool table, §12.5),
`lem-proto` (wire types, zero logic — the only thing bridge and server share, §4.2),
`lem-allocator` (fit math + ledgers, pure/testable, M7), `lem-arbiter` (per-host ledger authority,
**lib-only**, M10), `lem-http` (web leaf, M4).

## 4. The four laws that make the tree true (§4.6, §14)

1. **`lem-http` is a leaf:** handlers decode → one `lem-core` call → encode. No git, no fit math, no
   store access in handlers; `axum`/`hyper`/`tower` nowhere else — `deny.toml`, not discipline.
2. **Dependency direction is one-way** (diagram in §4.6). CLI, MCP shim and tests reach `lem-core`
   directly — “works over HTTP, broken from the CLI” is unrepresentable.
3. **`lem-bridge` depends on no server crate** — only `lem-proto`. That is what keeps the
   static-musl, tens-of-MB bridge promise (§4.2) enforceable instead of aspirational.
4. **Names are final.** `crates/*` carries the workspace names the §18 spike used
   ([§18](../PLAN/PLAN.md#18-appendix--m0-spike-layout)); the M1 lift in [Phase 1](../PLAN/PLAN-01-spike-and-config-store.md)
   was `git mv` + delete-the-spike-tree (§19.3), not a rewrite.

## 5. What never enters this repo (§19.4)

Runtime state lives where it runs and is ignored by git: the namespace git store (§5),
`artifacts/` (§5.3), `bridge-state/` (§4.4), redb files (§4.1), `target/`, `ui/dist`.
A nested git repo inside the tree is a known trap — the store is created outside or ignored, never
committed ([§18 note](../PLAN/PLAN.md#18-appendix--m0-spike-layout)).

## 6. Where do I look?

| Question | Answer lives in |
| --- | --- |
| What is this project? | [../README.md](../README.md) |
| Why is the architecture shaped like this? | [PLAN/PLAN.md](../PLAN/PLAN.md) §4–§12 |
| What gets built when? | [§13.1 phase index](../PLAN/PLAN.md#131-phase-plan) + the `PLAN-0N-*.md` files |
| Which crates, which binaries, which tree? | [§19](../PLAN/PLAN.md#19-appendix--repo--binary-layout) (norm) — this file (guide) |
| Store / install / spike layouts (not source)? | §5 (git store), §12.5 (install), §18 (M0 spike) |
| What did we review and decide? | [PLAN-REVIEW-2026-12-29.md](../PLAN/PLAN-REVIEW-2026-12-29.md) |
