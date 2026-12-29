# LLM Engine Manager

> **Preliminary / work in progress.** This repository currently contains the plan, not the code.
> See [PLAN/PLAN.md](PLAN/PLAN.md) for the design, data model and milestones, and the phase files
> `PLAN-01…PLAN-13` next to it for the implementation breakdown.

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
- **A name you choose, and as many as you want.** Every bridge has a **custom name**, and that name is how you
  address it (`/engines/{name}`, `lem engine status --bridge {name}`, `engine://{name}/live`). It is shown
  everywhere next to the engine type and the model — `qwen4-eval · strata · Qwen4-35B-A3B`. Ten bridges, one
  definition, the same model file, ten names: all legal, nothing collides.
- **The server finds the VRAM; cards get packed.** You say how much memory a bridge needs and whether it may
  share a card — not which card it gets. The allocator scans every host for free VRAM and co-locates small
  models (two 3B bridges on one card, a 3B in the leftover of a big one) while honouring `exclusive` requests.
  What it can prove fits, it places; what it cannot, it refuses with numbers.
- **Cores, too.** The same allocator hands out **CPU cores**: you configure only a count (and whether HT siblings
  may be used); the server finds free cores, preferring the socket/NUMA node beside the bridge's GPU. The bridge
  starts the engine under `taskset -c <cores>` when asked — or applies the same mask itself where no `taskset`
  exists in a container — and reports the mask it actually got.
- **Many machines, one arbiter each.** The server is one control plane for a fleet of k3s nodes or bare boxes,
  and every host runs an **arbiter** that owns the ledger for its own GPUs and cores. A placement is reserved,
  committed once the engine really started, and fenced by an epoch — so a restarted arbiter cannot hand out cards
  that are already busy, and losing the server never stops a running engine.
- **Set up once, then only commits.** On k3s the cluster gets three objects — server, operator, and a node-agent
  DaemonSet — plus one `lem host enroll` per machine. Every engine after that is added by a commit: no new
  Deployment, no ConfigMap, no Secret, no `kubectl`.
- **Some settings live on the request path.** Not every switch is a start flag: qwen4's speculative `mode` travels
  inside a per-request protocol line (`GEN_SP <mode> …`) and moves decode between 109 and 585 tok/s. There is no
  OpenAI-standard field for engine-internal decoding — llama.cpp configures speculation with startup flags
  (`--spec-type ngram-simple`, `draft-dflash`, …), and everything beyond the OpenAI sampling set (`top_k`, `min_p`,
  `cache_prompt`, `grammar`) is a body extension each engine spells its own way. So a parameter declares its scope —
  `arg`, `env` or `request` — plus a canonical name (`temperature`, `top_k`, `min_p`, `seed`, …) mapped to the
  engine's spelling, and how it is reached: a body field on a request the manager itself sends (`request.probe`, a
  benchmark, a sweep), a control endpoint, a control line on stdin, or **record only** when a caller or an
  engine-side wrapper makes the choice. Either way the value lands in the run record, so a fast run and a slow run
  stay distinguishable afterwards.
- **Nothing falls back silently.** An engine that maps an unknown value to its default without a word is answered
  by a declared `values` list, a commit-time refusal, and `runtime_param_unobserved` when a run cannot prove which
  value it used.
- **Works without k3s.** systemd units on a bare host, or `lem up` as one process on a single machine — the same
  registration protocol, the same git store, the same allocator, and no container runtime anywhere.
- **You can see what the hardware is doing.** Per bridge: its own VRAM and CPU time. Per GPU and host — read by
  one sampler per device, the arbiter: power draw and total energy, clocks and *why* they were throttled, PCIe and
  NVLink throughput, GPU memory-busy where the hardware reports it, host package power and pressure stall
  information. Every series carries its scope and its source, so a device-wide number is never plotted as if it
  belonged to one engine.
- **Transport is a leaf, not a layer cake.** The HTTP/WebSocket/MCP surface is its own Rust crate that decodes,
  calls one core function and encodes. No domain crate may import a web framework, and CI enforces it, because
  "works over HTTP, broken from the CLI" is a bug class worth designing out.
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
- **Agents can drive it, safely.** The server also speaks **MCP**, so a coding agent can read live status,
  search logs and propose config changes — always as a plan carrying a diff, a cost estimate and a rollback,
  applied only inside a budget, and committed as `agent:<id>` exactly like a human change. No MCP client? The
  same tools sit in one folder as self-describing, directly executable commands.
- **Auto-tune by agents.** Point an agent at an engine with an objective (tokens/s, load time, p99 first token,
  error rate) and a budget. The **server** runs the sweep as a job — one candidate, one run, one commit, one
  record — so every experiment stays attributable, comparable and revertible, and a tuner can never quietly
  redefine the metric it is being scored on.
- **Timestamps on everything.** The bridge stamps every stdout/stderr line with a receive timestamp and a
  sequence number, so an engine that writes bare `warning: out of memory` still lands on a precise timeline,
  in order, interleaved correctly with engines that do write their own timestamps.

## Architecture

Four parts — control-plane server, one arbiter per host, one bridge per engine, and the definitions — and only
one of them knows anything about a specific engine.

```
                 ┌────────────────────────────────────────────┐
   Browser  ────▶│  Server                                    │
   GUI / URLs    │  · definitions + configs = local git repo  │
  Agent ──MCP───▶│  · one API behind GUI, CLI and MCP         │
                 │  · registry (hosts, bridges, GPUs, cores)  │
                 │  · log store + index  · tune jobs          │
                 │  · asks each host arbiter for a grant      │
                 └───────────────▲────────────────────────────┘
                                 │ dial-out (one connection, no inbound port)
                                 │  ▸ push: definition + desired config (revisioned)
                                 │  ▸ report: runs, timestamped logs, telemetry
                                 │  ▸ placement: reserve / commit / release
                 ┌───────────────┴────────────────────────────┐
                 │  Bridge  (one per engine, custom name)     │
                 │  · persists the config it was given locally│
                 │  · renders argv/env → spawns + supervises  │
                 │  · taskset / affinity · cgroups · GPU pins │
                 │  · line reader → timestamps → JSONL log    │
                 │  · applies the definition's extraction spec│
                 │  · telemetry · load / unload / restart     │
                 └───────────────┬────────────────────────────┘
                                 │ exec + stdio
                         ┌───────┴──────┐
                         │  LLM engine  │  llama.cpp · Strata · vLLM · your script
                         └───────┬──────┘
```

- **Server** — the stateful control plane, **one per cluster**. Owns the git repository holding both the **engine
  definitions** and the **engine configs**, plus run records, the log store and its index, and the API every client
  reads. Its HTTP/WebSocket layer is a crate of its own that only decodes, calls one core function and encodes:
  GUI, CLI and MCP are three clients of the same core, so they cannot drift apart.
- **Arbiter** — one per host, and the **only writer of that host's GPU, VRAM and CPU-core ledger**. The server asks
  for a grant; the arbiter answers with cards, cores and an epoch — or refuses with the numbers behind it. Two
  engines can never be booked into the same memory, because two processes never decide about the same machine.
  On k3s the arbiter and its bridges share one node-agent pod (§Setup: k3s, systemd, or a single box).
- **Bridge** — the stateless-by-design part. A single small binary with **no engine knowledge built in**: it
  runs whatever the definition describes, next to the engine — as a sidecar container in the same k3s pod, as
  a systemd unit, or as a plain child process. It dials out, so it needs no inbound port and can sit behind NAT.
  It never talks to another node, and it never touches git.
- **Definition** — the per-engine part, and it is data. `argv` template, argument and env schema, health
  probe, log-format rules, metric rules, capability flags, load/unload action mapping.

## Adding an engine, end to end

1. Create a definition: in the GUI form, or `POST /definitions` (or drop a TOML file the server imports). All
   three produce the same committed object.
2. Preview it: paste or capture real log lines from the engine, and the GUI shows what your timestamp, level,
   field and metric rules extract from them — before anything is deployed.
3. Commit: the definition gets a revision, like any other config change.
4. Bind a bridge to it: choose the **custom name** you will address it by, the model, parameters, env, and
   either a host or "wherever VRAM is free" — also a commit.
5. The server pushes both to the bridge; the bridge persists them and starts the engine.

A new engine is therefore a data entry, and the same rule applies when an engine project renames a flag or
changes its log format: edit the definition, commit, done.

## Setup: k3s, systemd, or a single box

Three objects for the whole cluster — and then never again:

| Object | Role |
| --- | --- |
| `lem-server` | control plane: git store, API, UI, scheduler-lite, the only listener |
| `lem-operator` | renders from git whatever the cluster needs — **no CRDs**, because git already is the API |
| `lem-node` DaemonSet | one per host: that host's **arbiter** plus one supervised bridge process per engine placed there |

`lem host enroll --name l40-1` prints the single command a new node needs. The node generates its own key, the
server issues a short-lived certificate bound to that host, and the agent registers itself on boot — reporting the
host inventory and the bridges it is running, and taking its assignment back from the server. From then on
**adding an engine is a commit**: the arbiter grants VRAM and cores, the node agent starts the bridge child, and
the cluster API is not involved.

Four things stay deliberately absent, because each one would be a second source of truth:

- no per-bridge YAML,
- no ConfigMap or Secret holding engine config — the bundle arrives over the authenticated channel and the bridge
  persists it itself, so a `git revert` really is the undo,
- no kubeconfig inside bridges or arbiters — zero RBAC in the data plane, and restarts are actions, not
  `kubectl rollout restart`,
- no container image per engine build — engines live in the mounted run tree, so a rollout is a file copy plus a
  child restart.

One honest cost: because bridges are children of the node agent, an agent rollout restarts the engines it hosts —
after draining each one first. Where a model reload is too expensive to pay for an upgrade,
`agent.detach_engines = true` starts engines in a detached scope so they outlive the agent, at the price of
node-level process rights and having to stop them explicitly rather than implicitly.

### And without k3s

All of the above has exactly one dependency: the node-agent registration, not Kubernetes. The same design therefore
runs on plain machines:

- `lem-server.service` and `lem-node.service` on a systemd host — same binaries, different role. No container
  runtime, no device plugin, `/dev/nvidia*` directly, secrets from the read-only `0400` directory.
- `lem up` on one machine: control plane and node agent in a single process, wired in-process, so there is no HTTP,
  no TLS and no inbound port at all — while the git store, the arbiter, the ledger and the grants behave identically.
- `supervision = "systemd"` starts each engine as its own transient scope and lets the **bridge adopt** it rather
  than own it. `CPUAffinity=`, `MemoryMax=` and `OOMPolicy=` become systemd's job, and an agent restart costs no
  model reload. Exactly one supervisor per engine is a rule, not advice: two supervisors double-restart, and none
  leaves a zombie engine holding a grant.

Mixed fleets are ordinary — a k3s node and a systemd-only host register through the identical handshake and are
placed by the same allocator with the same rules.

## Compute allocation: GPU VRAM, CPU cores, load and unload

Each host reports its GPUs (count, UUID, memory, driver, topology), and each bridge reports what it actually uses.
The allocator — not the operator — picks the card: a request states how much VRAM a bridge needs and how it may
share (`any`, `exclusive`, `pin`, `host`), and the server searches every host's free VRAM before placing it.

- **Free-VRAM search**: the ledger of each card is `measured used + reserved by placed bridges + safety margin`.
  Cards are ranked by real headroom, then by topology (same socket/NUMA first), then by least disturbance to
  bridges already placed there.
- **Need is measured, not guessed**: weights at their quant + KV cache for the configured context per slot +
  graph/buffer reserve, plus the observed peak of previous runs of that model. A 3B model's need comes out small
  enough that co-location is the normal outcome, not an exception.
- **Co-location is first-class**: the ledger has many owners per card. Two 3B bridges, a 3B beside the leftovers
  of a big model, a small model beside an idle one — all fit and are placed. `exclusive` is a request a model
  makes, not the default.
- **Packing stays honest**: after each run the observed peak replaces the estimate for that `(model, config)`,
  and a bridge that peaked above its estimate gets a higher reservation. Nobody is packed into a card whose
  *observed* headroom is negative.
- **Refusal is arithmetic**: a start that will not fit says how much it needs, where it almost fit, and which
  knob to turn — smaller context, fewer layers on GPU, `count = 2`, another host, or unload a named bridge.
- **Many alike**: identical bridges (same definition, same model file) are independent instances; the custom
  name is what separates them in the ledger, the UI, the log header and the deep link.

**CPU cores** follow the same rule, jointly with the GPU placement:

- **You configure only a count**: `cpu = { cores = 16, ht = "no" }`. The server finds free cores on the chosen
  host, preferring the socket/NUMA node where the bridge's GPU landed.
- **HT is optional, never assumed**: `ht = "no"` hands out one thread per physical core; `"yes"` / `"prefer"`
  allows sibling threads of the same core — only where the host policy allows it *and* the definition declares
  the engine SMT-safe (or the operator set it explicitly). Without both, the allocator hands out distinct
  physical cores or refuses.
- **Cores are exclusive** (unlike VRAM, which packs): a core belongs to one bridge plus an OS reserve, and cores
  busy with non-managed processes are skipped from measured state rather than guessed.
- **The bridge enforces it**: `taskset -c <cpulist>` is prepended to argv when that mode is configured; otherwise
  the bridge sets its own affinity before `exec` — the same mask, with no `taskset` needed inside a container.
  The applied mask is reported back and compared with what the server sent; an engine spawning more threads than
  cores it was given raises `threads_overshoot`.
- **Visible and reversible**: chosen cores, the ledger row, and measured per-core load live on the bridge page.
  Changing the count is a commit plus a planned restart, never a live tweak.

`load` and `unload` are per-bridge actions with their own history entries. Unload is a graceful drain: requests
finish or time out, the model is released, and the process either stays warm and idle or stops, per policy.
Which mechanism an engine uses for load/unload (an HTTP endpoint, a signal, or a restart) is declared in the
definition — not hardcoded.

### Across machines

One control plane for a cluster — k3s nodes, bare boxes, or a mix. Each host runs one **arbiter**, the single
writer of that host's GPU/VRAM/core ledger; the server asks arbiters for grants and writes history to git. Nodes
never write git, so there is exactly one writer for history and one per machine for resources.

- **Reservations expire.** A grant that is never committed (the engine did not start) returns its VRAM and cores to
  the pool after its TTL — a crash mid-start cannot leak memory forever.
- **Epochs fence stale answers.** Every arbiter restart raises its epoch, and a bridge refuses an older grant
  rather than starting on cards that are already busy.
- **Locality is checked before asking.** A host that cannot read the model path, or does not match the label
  request, is not a candidate — so "the weights are on the other node" is a refusal that names the host, not a pod
  stuck in `ContainerCreating`.
- **Nothing dies with the server.** Bridges keep running from their cached bundle, arbiters keep their leases, and
  the only thing that stops is new placement.
- **Headroom is measured on four axes, not one.** Each card's ledger carries free VRAM, power headroom, memory
  busy-ness and NUMA/PCIe locality, all sampled by the arbiter — one reader per device, because profiling and link
  counters are device-exclusive. Packing on VRAM alone would stack small models until they starve each other for
  bandwidth.

## Agents, MCP and auto-tune

The same API that drives the GUI is exposed as an **MCP server**, so an AI assistant can operate the fleet with
the tools it already has. Three doors, one set of rules:

| Door | Who | Notes |
| --- | --- | --- |
| GUI | a human at a screen | forms built from the definition's schema |
| CLI (`lem`) | a human in a terminal | scriptable, identical surface |
| MCP | an AI agent | scoped token, named actor, budgeted |

- **Nothing exists only behind MCP.** Every tool is an API route, every write is a git commit, and every
  commit caused by an agent carries `Lem-Actor: mcp:<id>` plus the job id — so history says who did it, always.
- **Plan before touching anything.** `config.plan` returns the diff, what will change on restart, how long the
  drain and reload cost, and the exact rollback. `config.apply` needs that plan's short-lived token *and* the
  revision it was computed against, so an agent racing a human gets refused rather than silently winning.
- **Structured answers, not log dumps.** Because log extraction is configuration, an agent reads
  `3 oom events · peak vram_used_gib 23.6 · load took 214 s` with the run id and revision attached — and the
  reviewer can open the deep link to check the claim.
- **Auto-tune is a server-side job.** The agent supplies the objective and the budget; the server renders each
  candidate, commits it, runs it, measures it, records it, and ranks the results. Candidates may only touch
  arguments the definition explicitly marks `tunable`, within their declared `min`/`max`, and any candidate the
  GPU fit check rejects is refused before it burns a model reload.
- **Guardrails are the server's, not the agent's.** `max_candidates`, wall-clock budget, minimum seconds between
  restarts (a reload costs minutes and tens of GB), stop-on-error-events, one tuner per engine via a lease, and
  `apply = "manual"` for engines declared production — there the job stops at a proposed commit.
- **Numbers stay honest.** A job pins the extraction-spec revision it scored with (jobs using different rules
  are marked non-comparable), an agent cannot edit the metric that scores it inside its own job, the current
  config is re-measured at the start and end to establish the noise floor, and a report always names the host,
  the GPU set, the engine build hash and what was *not* measured.

### One place, MCP optional

MCP is one rendering of the tool table, not a requirement. The same tools are ordinary commands an agent can just
run — one folder to point it at, one binary on `PATH`:

```
~/.local/share/lem/            (or /opt/lem, mounted read-only into the agent's sandbox)
├── AGENTS.md                  what each tool does, when to use it, what it costs, what it refuses
├── tools.json                 the machine-readable surface — the same payload as MCP tools/list
├── TOOLS.md                   the same table as prose, for agents that only read files
├── tools/<name>               one generated wrapper per tool
└── ../../bin/lem              the binary; every tool is also `lem <group> <tool>`
```

An agent with no MCP support still gets the whole picture:

| It can | How |
| --- | --- |
| discover | `lem tools list --json` — name, description, JSON Schema input, `mutating`, cost class |
| inspect | `lem tools describe tune.start --json`, or just read `AGENTS.md` |
| call | `lem engine status --bridge qwen4-eval --json` or `lem tools run engine.status '{"bridge":"qwen4-eval"}'` |
| preview a write | `--dry-run` on anything mutating: diff, restart cost, exact rollback |
| bootstrap itself | `lem agent bootstrap --target agents-md` drops the pointer file into its own project; `--target mcp-config` emits the MCP entry instead |
| work without the binary | `GET /.well-known/lem-tools.json`, or `lem tools export --format md` |

So the interface an agent sees is **one committed artifact**, rendered as CLI help, MCP tools, OpenAPI and markdown
from a single registry — there is no second, drift-prone description of "how to talk to the manager" anywhere.

## Deep links

`{engine}` in every URL below is that bridge's **custom name** — the same name the CLI takes as `--bridge` and MCP
takes as `bridge`. Engine type and model appear in the page header beside it, never instead of it.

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
| `/engines/{engine}/tune`                    | Tuning objectives, budgets, the sweep in progress |
| `/tune/{job_id}`                            | One tuning job: candidates, revisions, outcome     |

## Status

Pre-implementation. Scope, data model and milestones are in [PLAN/PLAN.md](PLAN/PLAN.md), cut into
13 phases ([PLAN/§13.1](PLAN/PLAN.md#131-phase-plan)).
M0 is the spike that validates three things at once: the log-timestamping model, the git-bound run record, and
whether a purely declarative extraction spec really is enough to parse a real engine's output.

| Area              | Now |
| ----------------- | --- |
| Server / registry | design |
| Bridge            | design |
| Engine definitions | design, with Strata + llama.cpp + generic `exec` as the first three |
| GUI               | design |
| Compute allocator (GPU + cores) | design |
| Multi-host (arbiter per node) | design |
| k3s setup (node agent, enrolment) | design |
| Non-k3s install (systemd, `lem up`) | design |
| Runtime parameters (per request) | design |
| Resource telemetry | design |
| Agent interface (MCP + CLI tools) | design |
| Auto-tune jobs    | design |

## Repository layout

```
LLM-Engine-Manager/
├── README.md          you are here
├── AGENTS.md          working rules for agents/contributors (+ `.progress/` protocol)
├── LICENSE
├── docs/
│   └── REPO-STRUCTURE.md   guide to the current + planned tree (spec: PLAN §19)
├── .progress/         local-only agent coordination (gitignored except `.gitkeep`)
└── PLAN/
    ├── PLAN.md                design, data model, milestones, open questions (the spec)
    ├── PLAN-01…PLAN-13.md     one file per implementation phase, linked to and from PLAN.md
    └── PLAN-REVIEW-*.md       dated reviews of plan + phases
```

The source tree and the crate→binary layout for the code itself are fixed by
[PLAN/PLAN.md §19](PLAN/PLAN.md#19-appendix--repo--binary-layout): one Cargo workspace under `crates/`,
binaries `lem`, `lem-bridge`, `lem-server` (M4), `lem-node` (M10), `lem-operator` (M12).

## License

MIT — see [LICENSE](LICENSE).
