# m0-spike — PLAN-01 (M0 + M1) verification tree

Run everything: `./verify.sh` (builds, runs unit tests, then the 12 acceptance checks of
[PLAN-01](../PLAN/PLAN-01-spike-and-config-store.md) §13-M0/M1 + §17).

```
./verify.sh                                  # M0/M1 acceptance, self-contained
./target/debug/lem --help                    # CLI door
printf '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ./target/debug/lem mcp   # MCP door
```

Layout = [PLAN.md §18](../PLAN/PLAN.md#18-appendix--m0-spike-layout) (+ `lem-proto`, §19).
`store/`, `artifacts/`, `bridge-state/` are runtime state — git-ignored by the source repo (§18 note).

## What `verify.sh` proves (12 checks, all green 2026-12-29)

- every record carries `seq`+`ingest_ts`+provenance; mixed timestamps detected **purely from the
  spec file**; `13:10:51.123` gets its date from `run_start` (`date_from`)
- 400 `\r` progress updates on ONE line → one `seq`, 1 `line` + 399 `update` events (§6.1)
- silence ⇒ `gap` marker; over-long line ⇒ `[truncated N bytes]` + `truncated:true` field
- `[error.oom]` rule added *as a commit* changes behavior with zero code; `unless = ["no error"]`
  excuses the real log's trap line (`upload no error, sync no error`)
- typed events/metrics: `model_loaded.seconds = 1.8` (float), `decode_toks_per_s = 50.0`
- run-record commit binds log ↔ config_rev ↔ definition_rev ↔ model_sha256 ↔ artifact sha
- artifacts content-addressed (`sha256sum` of file == its name); a/b bridges never collide
- M1: 3 arg/env edits + 1 extract rule = 4 commits, each explained by its subject line
- secrets: git and bundle carry only `secret:<name>` refs; missing secret ⇒ `waiting_for_secret`
- offline boot: with the store moved away, the engine runs from `bundle.json` alone, WAL grows,
  git untouched
- two doors, one registry: `tools list --json` == `interface/tools.json` == MCP `tools/list`;
  the same `logs.search` question answered byte-identically through CLI and MCP (§17.7)

Real-data run (local, not committed): 3961-line Strata production log → 3961 records, 29 native
timestamps, 488 tok/s metrics, 0 false-positive errors.

## Honest deviations from the plan (all deferred on purpose)

| Deviation | Where it lands properly |
| --- | --- |
| Engine stand-in: fixture replay via `/bin/cat` (reader/store/contracts are real) | P2 spawns + supervises the real engine (§4.2) |
| Artifacts raw `.jsonl`, not `.jsonl.gz` | P2 (contract unchanged: sha256 names it) |
| Run open+close committed atomically after the run | P2 (open at start; WAL replay on reconnect) |
| `regex` in the bridge, not `regex-lite` | gated by the P3 day-one split spike (review A2) |
| `[noise]`/`[redact]` blocks not evaluated yet; `at`/`date_from` partly honored | P3 (§7 full vocabulary) |
| `git` CLI instead of gix; heartbeat 60 s ⇒ 0.5–1.5 s in tests; `lem mcp` = line-delimited JSON-RPC | P2/P4; timer is a config value; framing follows MCP stdio |
| No `pid_match`, no restart-with-backoff yet | P2 acceptance row |
