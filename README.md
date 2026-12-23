# LLM Engine Manager

> **Preliminary / work in progress.** This repository currently contains the plan, not the code.
> See [PLAN.md](PLAN.md) for the design, data model and milestones.

Run, configure, watch and **remember** any local LLM engine — llama.cpp, Strata, vLLM, SGLang,
Ollama, TensorRT-LLM, or a shell script you wrote yourself. **Without writing a line of code for it.**

This project generalizes the runtime and management layer around [Strata](https://github.com/Niko1221/Strata)
into an **engine-agnostic manager**: one place to start an engine, edit the parameters and environment
variables it starts with, pin it to specific GPUs, load or unload a model, and look back afterwards at
*which exact settings produced which exact log line*.

## Why

Today, engine operations are scattered. A run typically has a config file next to a log file, and
reconstructing "what was running when this happened" means grepping timestamps, shell history and
`CHANGELOG.md` files by hand. The things that are hard to do today are exactly the ones made first-class here:

| Question                                        | Answer here                                        |
| ----------------------------------------------- | -------------------------------------------------- |
| How is this engine running **right now**?        | Live status view, addressable by URL                |
| Which parameters/env produced **that** log line? | Every run is bound to a git commit of its config    |
| What changed between **yesterday and today**?    | Diff of revisions, browsable in the GUI             |
| Which **GPU** is this model on, and can it fit?  | Per-engine GPU allocation plus observed VRAM        |
| Is the model **loaded** or do I pay on first hit? | Explicit load / unload actions with their own history |

## What it does

- **No code per engine.** An engine is a **declarative definition**: how to build its command line, what
  its parameters and env variables are, how to probe health, how to recognise timestamps, levels, errors
  and metrics in its output. Definitions are created in the GUI or handed to the API — never compiled in.
- **Log parsing is configuration.** Which regex marks a timestamp, which one marks a level, which fields to
  pull out of a line, what counts as an error, which numbers to plot — all of it lives in the definition, and
  it is versioned and diffable like any other setting. The GUI previews your rules against real captured lines.
- **Config comes from the server, and the bridge keeps it.** The bridge receives its engine definition and
  its desired state from the server, persists it locally, and starts from that copy. It keeps running with
  the last known good config through a server outage or its own restart.
- **GUI-editable configuration, versioned by git.** Parameters and env variables are edited in the web UI,
  validated against the definition's schema, and written as a **commit** in a local git repository. No config
  ever lives only in memory or in a shell history line.
- **Logs and configs versioned together.** Every run records the commit of its config, the commit of its
  definition and the sha256 of engine and model files, in one immutable run record. Any log line traces back
  to the settings that produced it, and any revision can be replayed.
- **History you can browse.** Revision list, per-revision diff, timeline of runs, jump from a log line to the
  config that was active when it was written.
- **Deep links.** Engines, models, history and live status all have stable URLs, so a status page, a bug
  report or a chat message can point straight at one engine's last crash.
- **GPU management.** GPU inventory per host, explicit assignment per engine, exclusive or shared placement,
  a fit check before start, and observed utilisation and VRAM afterwards.
- **Load / unload.** Warm a model into memory before the first request, drop it to free VRAM for another
  engine — as an action with its own entry in history, not a restart by hand.
- **Timestamps on everything.** The bridge stamps every stdout/stderr line with a receive timestamp and a
  sequence number, so an engine that writes bare `warning: out of memory` still lands on a precise timeline,
  in order, interleaved correctly with engines that do write their own timestamps.

## Architecture

Three parts, and only one of them is per-engine.

```
                 ┌──────────────────────────────────────────┐
   Browser  ─────▶│  Server                                  │
   GUI / URLs     │  · definitions + configs = local git repo │
                 │  · registry (engines, hosts, GPUs, runs)  │
                 │  · log store + index  · HTTP API + UI     │
                 └───────────────▲──────────────────────────┘
                                 │ dial-out (one connection, no inbound port)
                                 │  ▸ push: definition + desired config (revisioned)
                                 │  ▸ report: runs, timestamped logs, telemetry
                 ┌───────────────┴──────────────────────────┐
                 │  Bridge  (one per engine, lightweight)     │
                 │  · persists the config it was given locally │
                 │  · renders argv/env → spawns + supervises   │
                 │  · line reader → timestamps → JSONL log     │
                 │  · applies the definition's extraction rules│
                 │  · telemetry · load / unload / restart      │
                 └───────────────┬──────────────────────────┘
                                 │ exec + stdio
                          ┌──────┴───────┐
                          │ LLM engine   │  llama.cpp · Strata · vLLM · your script
                          └──────────────┘
```

- **Server** — the stateful part. Owns the git repository holding both the **engine definitions** and the
  **engine configs**, plus run records, the log store and its index, and the API the UI reads. One per cluster or box.
- **Bridge** — the stateless-by-design part. A single small binary with **no engine knowledge built in**: it
  runs whatever the definition describes, next to the engine — as a sidecar container in the same k3s pod, as
  a systemd unit, or as a plain child process. It dials out, so it needs no inbound port and can sit behind NAT.
- **Definition** — the per-engine part, and it is data. `argv` template, argument and env schema, health
  probe, log-format rules, metric rules, capability flags, load/unload action mapping.

## Adding an engine, end to end

1. Create a definition: in the GUI form, or `POST /definitions` (or drop a TOML file the server imports). All
   three produce the same committed object.
2. Preview it: paste or capture real log lines from the engine, and the GUI shows what your timestamp, level,
   field and metric rules extract from them — before anything is deployed.
3. Commit: the definition gets a revision, like any other config change.
4. Bind an engine to it: choose host, GPUs, model, parameters, env — also a commit.
5. The server pushes both to the bridge; the bridge persists them and starts the engine.

A new engine is therefore a data entry, and the same rule applies when an engine project renames a flag or
changes its log format: edit the definition, commit, done.

## GPU allocation and load/unload

Each host reports its GPUs (count, UUID, memory, driver, topology). The allocator keeps an explicit table of
which engine holds which GPU and refuses a start that cannot fit — based on a measured estimate per model plus
the observed VRAM of previous runs of the same revision, not on a guess.

`load` and `unload` are per-engine actions with their own history entries. Unload is a graceful drain: requests
finish or time out, the model is released, and the process either stays warm and idle or stops, per policy.
Which mechanism an engine uses for load/unload (an HTTP endpoint, a signal, or a restart) is declared in the
definition — not hardcoded.

## Deep links

| URL                                        | Shows                                          |
| ------------------------------------------ | ---------------------------------------------- |
| `/engines`                                  | All engines, live state at a glance             |
| `/engines/{engine}`                         | One engine: current config, GPUs, actions       |
| `/engines/{engine}/live`                    | Tailing log + telemetry                         |
| `/engines/{engine}/history`                 | Revisions and runs, filterable by time          |
| `/engines/{engine}/history/{rev}`           | One revision, diffed against its parent         |
| `/engines/{engine}/compare?from={a}&to={b}` | Side-by-side config + outcome comparison        |
| `/models/{model}`                           | Every engine serving this model, on which GPU   |
| `/hosts/{host}/gpus`                        | GPU inventory and current allocation            |
| `/definitions/{definition}`                 | The definition itself: schema, log rules, edits  |

## Status

Pre-implementation. Scope, data model and milestones are in [PLAN.md](PLAN.md).
M0 is the spike that validates three things at once: the log-timestamping model, the git-bound run record, and
whether a purely declarative extraction spec really is enough to parse a real engine's output.

| Area              | Now |
| ----------------- | --- |
| Server / registry | design |
| Bridge            | design |
| Engine definitions | design, with Strata + llama.cpp + generic `exec` as the first three |
| GUI               | design |
| GPU allocator     | design |

## Repository layout

```
LLM-Engine-Manager/
├── README.md      you are here
└── PLAN.md        design, data model, milestones, open questions
```

## License

MIT — see [LICENSE](LICENSE).
