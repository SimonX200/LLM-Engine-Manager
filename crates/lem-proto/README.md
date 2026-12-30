# lem-proto

Wire types and tiny pure helpers — the shared vocabulary of `lem`, with **zero logic** (PLAN §19).

## Purpose

Every component that talks about a bundle, a frame, a log record or a revision speaks the
same `lem-proto` types. Keeping them here (and nothing else) makes the server ↔ bridge ↔
CLI protocol a single, reviewable artifact.

## What it contains

- `Bundle` v2 + `LaunchTemplate` (raw `{{ … }}` templates, never rendered), model/revision refs
- the frame enum (offer/apply/status/log/drift/telemetry/…) with canonical wire strings
- `BridgeState` wire names, `LogRecord` (incl. `update_idx`), `DriftReport`, policy structs
- canonical helpers: `sha256_hex`, `content_sha256`, `now_utc`, `strip_utf8_bom`
- `validate_bridge_name` — the single-sourced §4.5 bridge-name rule shared by CLI and bridge

## What must never live here

Rendering, validation gates, persistence, supervision, transport, anything with I/O.
If code needs a decision, the decision belongs in `lem-bridge` or `lem-server` (later).

## Consumers

`lem-bridge`, `lem-store`, `lem-registry`, `lem` (CLI), and later `lem-http`/`lem-node`
(composition roots keep `main()` only).
