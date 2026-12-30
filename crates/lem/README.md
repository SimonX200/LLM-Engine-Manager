# lem

The `lem` CLI — operator-facing entrypoint and, in the M0/M2 spike shape, the transitional
server role (PLAN §12, §17).

## Purpose

Human/agent command surface over the store and the bridge-state cache: `store init`,
`definition commit`, `bridge new/push/set/run`, `tools render/list`, `config get`, run
records with §5.1 git trailers. Exit codes follow §12.5 (usage 2, precondition 3, data
error `bundle_invalid` 2, internal 1) and errors print as machine-readable records.

## Shape

- `main.rs` — dispatch (module split under T4c into `src/cli/*` per command group).
- Bundle building: assembles a `lem_proto::Bundle` from the store and hands it to the bridge's
  `apply_bundle` — the §4.4 validate-before-apply gate, so an invalid bundle never reaches disk.
- `bridge run` stays an in-process one-shot dev path; production supervision is the separate
  `lem-bridge` binary (split documented in `crates/lem-bridge/`).

## Hard boundaries (§19)

`main()` is a composition root — business logic lives in `lem-store`/`lem-registry`/`lem-bridge`
/`lem-proto`. The CLI never bypasses `apply_bundle` to write bridge state, and never talks to
engines directly. Tests live in `tests/` (integration harnesses), shared helpers in
`tests/common/`.
