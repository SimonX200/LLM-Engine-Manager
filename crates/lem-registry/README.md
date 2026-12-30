# lem-registry

The one table of tool records (PLAN §12.5).

## Purpose

Single source of truth for the tool surface. CLI help, the committed
`interface/tools.json`, and MCP `tools/list` are all rendered from `tools()`, and `call()`
is the single dispatch both doors use — so "the two descriptions differ" or "works over
MCP but broken from the CLI" are structurally impossible.

## What it contains

- `ToolRecord`: full machine-readable metadata (name, description, input schema, exit-code
  semantics) — every consumer renders the same fields; the MCP dialect transform is only
  `input_schema` → `inputSchema`.
- `call()`: validated dispatch shared by the CLI and the MCP door.
- The `config.get` door (reads user config; strips a leading UTF-8 BOM per the repo rule).

## What must never live here

Command implementations with I/O side effects beyond reading the store — those are owned by
the `lem` CLI handlers, which stay thin over registry-declared operations. No proto types of
its own (uses `lem-proto`), no bridge logic.
