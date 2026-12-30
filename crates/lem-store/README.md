# lem-store

Git + artifact access for the config store (PLAN §4.1, §5).

## Purpose

Wraps the store repository (definitions, interfaces, bridge desired configs) and the
content-addressed artifact directory. It is the **only** component allowed to write git, and
every mutation is exactly one commit with the §5.1 trailer set (actor, reason, revision,
definition, date).

## Contract (spike-grade today, product-grade later)

- Today it shells out to the `git` binary (§18); the product swaps in `gix`/libgit — the
  *contract* is what other crates depend on, not the implementation.
- Revisions are content-addressed; `definition_unit_rev` hashes `definition.toml ++ extract.toml`.
- Artifacts are sha256-named content-addressed blobs; **git never holds raw log bytes** (§5.3).
- Rejections are atomic: a failed mutation leaves the store byte-identical.

## What must never live here

Protocol types (→ `lem-proto`), validation or supervision logic, anything engine-specific.
