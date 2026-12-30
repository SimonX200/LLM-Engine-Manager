# PLAN — LLM Engine Manager

Status: **P1 (M0+M1) closed 2026-12-30** — workspace live per §19 (`crates/`; spike lifted in `ba5cffe`, review fixes `0b95990…aecebad`); `verify.sh` 22/22 incl. `cargo deny check` · 2026-12-23 · English · name `lem` locked 2026-12-29 (was §16 Q5)

Implementation is cut into 13 phases ([§13.1](#131-phase-plan)), one file per phase
(`PLAN-01-…` … `PLAN-13-…`). The phase files are working scopes with explicit dependencies and
acceptance; **this document remains the single spec** — on any conflict, the sections it references win.
Review of plan + phases: [PLAN-REVIEW-2026-12-29](PLAN-REVIEW-2026-12-29.md).

## 1. Goal

Turn the Strata-specific server/runtime layer into a **generic manager for arbitrary LLM engines**.

Required outcome:

1. Support and manage any LLM engine, not only Strata.
2. Parameters and ENV variables of an engine editable through a GUI, and **versioned** through a local git repository.
3. Monitoring logs kept **versioned together with the configs** (parameters + env), and identifiable — a log is always attributable to the config that produced it.
4. History is **browsable** (revisions, diffs, past runs).
5. **Direct links via URL** to engines, models, history and live status.
6. **Management of the GPUs assigned per engine**, plus **load/unload** of models.
7. A **server** that persists all of this, and a **bridge** that runs per engine in the workload (e.g. inside a k3s deployment) and is **light weight**.
8. **All logs get timestamps**, even when the engine itself writes none.
9. The bridge **receives its engine config from the server and persists it**. That config is authored in the server GUI or handed to the server by other means (API, CLI, file import, git).
10. **No code per engine.** Not in the bridge, not in the server. An engine is fully described by declarative data.
11. **Everything extracted from engine logs is configured, not coded** — timestamps, levels, error detection, structured fields, metrics.
12. The server also speaks **MCP**, so AI agents can read status, configs and logs and **auto-tune configs** — through the same API the GUI uses, never around it.
13. Auto-tuning is **bounded and auditable**: the agent proposes, the **server** executes the sweep as a job, and every candidate ends up as its own commit, run record and comparable number.
14. **MCP is optional, discoverability is not.** The same tool surface must also be an ordinary, directly executable command an agent can find at **one place** and self-describe like an MCP manifest — no MCP client required.
15. Every bridge has a **custom name** chosen by the operator. It is how the bridge is addressed, and it is shown everywhere next to the engine type and the model. Arbitrarily many identical bridges may run at once — including on the same model.
16. The server **finds free GPU VRAM** across hosts by itself, and several bridges/models may share one GPU — a 3B model is the normal case, not an exception.
17. **CPU cores are managed too.** The operator configures only a **count** (plus whether hyperthread siblings are permitted); the server finds free cores. The bridge starts the engine under `taskset` when that mode is selected — or applies the same mask itself — and HT cores are used only where the host allows it and the engine declares it SMT-safe.
18. The **HTTP layer is a module of its own** — a transport crate that only decodes, calls one core entry point and encodes. No domain logic, no allocation arithmetic, no store access inside it, and no other crate may depend on it.
19. The server works across **several machines (k3s nodes)**. Allocation therefore runs through **one arbiter per host**, which owns the ledger of that host's GPUs, VRAM and CPU cores.
20. **Real resource usage is measured, not inferred** — per bridge, per GPU and per host: VRAM, GPU power and clocks (incl. throttling reasons), CPU time and package power, PCIe and NVLink throughput, and GPU/CPU memory bandwidth wherever the hardware exposes it. Telemetry feeds placement decisions, it is not decoration.
21. **Setting up bridges and arbiters on k3s is centrally simple.** One node agent per host (arbiter plus its bridges), one-time host enrolment, and every further engine added by a commit — no per-bridge manifests, no manual kubectl.
22. **All of it also runs without k3s.** A systemd host and a single-box install with no container runtime at all are first-class targets — the same registration protocol, the same git store, the same allocator.
23. **Some settings are per request, and the manager must cope.** Real engines take decisive switches on the request path (qwen4's `mode` travels inside a per-request `GEN_SP …` line on the child's stdin, not in argv). Those parameters need a declared scope, a declared way to set or merely observe them, and a place in the run record — otherwise a run cannot be attributed to what it actually did.

Requirements 9–23 are what decide the architecture: the engine-facing half of the system is a
**configuration interpreter**, not a set of plugins.

## 2. Non-goals (v1)

- Not an inference server, not a router/proxy in the request path. Traffic may go straight to the engine.
- No multi-tenant accounts, no organisation/RBAC model. Owner-local, single trust domain, like the Strata management bridge today.
- No cluster autoscaler, no general container platform. k3s is a *supported deployment target*, not a dependency: systemd hosts and a single-box install are equally first-class (§4.9).
- No reimplementation of engine-specific tuning (expert caches, layer splits, quantisation choices). Those are parameters a definition exposes.
- **No embedded scripting** (Lua/JS/WASM) in v1. If regex + field extraction + declarative actions cannot describe an engine, that engine is out of scope for v1 and gets recorded as such (§11).

## 3. Existing ground to reuse

The Strata workspace already contains the primitives this project generalises, so the plan reuses their ideas rather than inventing them:

| Existing | What it proves | How it is reused |
| --- | --- | --- |
| `Strata/terminal/strata-<model>.json` | A run config is already declarative: `exe`, `args`, `cwd`, `port`, `gpu`, `model_name`, `vision` | Becomes the canonical engine-desired-state document |
| `strata-<model>.json` + `strata-<model>.log` side by side | Config and log already co-located, but only by filename convention | Replaced by an explicit commit binding |
| `Strata-Tools/strata_engine_deploy.sh` | Rollout with per-service `CHANGELOG.md`, sha256 of old/new binary, timestamped backup folder, rollback command | Generalised into "every change is a committed record with hashes" |
| `terminal/strata_control/` (`gpu_roles.py`, `gpu_fit.py`, `components.py`, `discovery.py`, `childenv.py`) | GPU roles, fit checks, discovery and child-env construction are solved problems — but hardcoded per engine | Extracted into the definition schema + host inventory. That Python is a **spec source for the data model**, never linked from the manager |
| Log lines with `[strata] 2026-12-11 17:18:11` beside lines with no timestamp at all | One engine emits mixed timestamp discipline in a single stream | Proves extraction needs per-rule matching with an ingest fallback, not one global format |
| `docs/MANAGEMENT_PROTOCOL.md` | One-shot JSON stdin/stdout management bridge with plan/execute split, revision ids, owner/instance identity | Adopted: **plan → execute** for every mutating action, plus optimistic revision checks |
| k3s pods with `hostPath` run trees and the `services` namespace | Engine runs in a pod; a rollout is a file copy plus `kubectl rollout restart` | Bridge runs as a sidecar in the same pod; the server triggers restarts through the bridge, not through kubectl |

## 4. Components

### 4.1 Server (`lem-server`)

Stateful control plane. **One per cluster, not one per node** (§4.7). Responsibilities:

- **Definition store**: the engine definitions (§4.3), git-versioned, validated, served to bridges.
- **Config store**: a **local git repository** is the source of truth for desired state (§5).
- **Registry**: hosts, engines, models, GPU inventory, allocation table, run records.
- **Run/log store**: append-only artifact store for timestamped JSONL logs, plus the index that makes them searchable.
- **API + UI**: HTTP JSON API and a static web UI; the API is the only way in, so CLI, UI and MCP stay equivalent. The HTTP layer itself is a separate crate — transport only (§4.6).
- **MCP facade** (§12): the same API exposed as MCP tools, resources and prompts for AI agents — scoped tokens, budgets, named actors. A translation layer, never a second implementation.
- **Tool registry** (§12.5): the one table of tool records every door renders — CLI, MCP, OpenAPI, `AGENTS.md`.
- **Tune jobs** (§12.4): server-side sweeps over a declarative search space, producing ordinary revisioned runs.
- **Scheduler-lite**: decides *which* bridge owns *which* engine and **which host** is asked for placement — by labels, model-path visibility and §9 headroom; no general container scheduling.
- **Allocator client**: the server does not hold a global VRAM/core ledger. It asks the **arbiter of each candidate host** for a grant (§4.7) and commits the result.

Persistence split: git holds **desired state + records**, an embedded pure-Rust store (`redb` first, §15)
holds **observed state and the index** (live telemetry, last-seen, log offsets, GPU measurements). Observed
state is rebuildable from bridge reports; desired state never is, which is why it lives in git. **Only the server
writes git** — arbiters and bridges never do, so a multi-node fleet still has exactly one writer for history (§4.7).

### 4.2 Bridge (`lem-bridge`)

Runs **once per engine**, next to it. Constraints: one static musl binary, no runtime install, no shell on the
hot path, low idle CPU, a few tens of MB RSS, works with `hostPath`-only mounts and no privileged mode.

**Contains zero engine knowledge.** Its behaviour is fully determined by the bundle it was given (§4.4):

- Connects **outbound only** to the server (HTTPS + WebSocket, §15) with reconnect + local buffering. It never
  talks to another node, and it never talks to git.
- **Receives, validates and persists** that bundle, then stays self-sufficient: it renders argv/env and supervises
  the engine from the on-disk copy even if the server never answers again.
- **Spawns** the engine: argv array built from the definition's template, env map, cwd, user, ulimits, CPU
  affinity (§9.2, as `taskset -c` or its own `sched_setaffinity`), optional cgroup CPU/memory limits.
- **Supervises**: start/stop/restart, graceful drain, kill-after-timeout, restart-with-backoff, crash classification by exit signal.
- **Reads stdout+stderr** line by line, assigns timestamps (§6), applies the extraction spec (§7), writes local JSONL, forwards.
- **Telemetry**: its own CPU time and RSS, the VRAM it holds, per-process SM utilisation where the driver allows
  it, and the engine's own `/metrics`/health poll. Device-wide counters (power, clocks, PCIe/NVLink, bandwidth)
  come from the host's arbiter, which is the single reader per GPU (§9.3).
- **Actions**: `load`, `unload`, `restart`, `stop`, `collect-evidence`, each mapped declaratively in the definition.
- **Reports drift**: returns the argv/env it actually launched so the server can compare against what it sent.
- Owns nothing durable beyond a local WAL and its config copy, so logs survive a server outage and replay by run id.

Size target: `bridge < 15 MB static binary` (musl, `regex-lite` for §7 rules), `p95 idle CPU < 0.5 %`,
`log throughput ≥ 5 MB/s` per engine.

### 4.3 Engine definition — the only per-engine thing, and it is data

One definition object, git-versioned, referenced by every engine instance that uses it. No code, no plugins, no scripts.

```
definitions/strata/
├── definition.toml      identity, argv template, arg schema, env schema, capabilities
├── probe.toml           readiness / liveness / metrics: path, method, expected, timeout, JSONPath of value
├── extract.toml         how to read the engine's log: timestamp, level, fields, errors, metrics, noise
└── actions.toml         load / unload / restart → HTTP call, signal, or restart; each with a success test
```

`definition.toml`:

```toml
[id]
name = "strata"
version = 4                      # bumped by the server on every accepted edit

[launch]
exe = "{{ cfg.exe }}"            # template over the schema below; no code in template expressions
args = ["--serve", "{{ each args }}"]
cwd = "{{ cfg.cwd }}"
env_file = "{{ cfg.env_file }}"
pid_match = "strata --serve"     # lets the bridge re-adopt an engine it did not start

[[schema.args]]
name = "--max-context"
type = "int"
unit = "tokens"
min = 2048
max = 1048576
default = 131072
hot = false                      # true ⇒ applyable without restart
tunable = true                   # an agent may sweep this within min..max (§12.4); default false
step = 2048                      # grid the tuner walks; absent ⇒ derive a grid from min..max
help = "from --help: --max-context N"

[[schema.env]]
name = "STRATA_SM86_PERF"
type = "bool"
default = true
secret = false

[[schema.request]]                    # the third scope: per request, not at spawn (§4.10)
name = "mode"
type = "enum"
values = ["hybrid", "dflash2", "nospec"]   # declared: an unknown value is refused, not defaulted
default = "hybrid"
delivery = "delegate"                 # stdin_protocol | http_control | caller_supplied | env_restart (§4.10)
observed_as = "event.req.mode"          # how the engine proves which value it used (§7)
maps_to = "body.spec_mode"              # canonical name → engine spelling (§4.10)
tunable = true
```

`extract.toml` (§7) and `probe.toml` follow the same rule: named patterns, matched by regex or JSONPath, never by code.

**Capability flags** drive what the UI offers, and they are asserted, not assumed: `supports_load`,
`supports_unload`, `hot_args`, `multi_gpu`, `metrics_format = "prometheus" | "json" | "none"`,
`log_format = "mixed" | "plain"`. A probe can *verify* a flag at startup and report `capability_mismatch`
instead of the UI silently offering a button that does nothing.

### 4.4 Config delivery and bridge persistence (requirement 9)

The unit that travels from server to bridge is a **bundle**:

```
bundle = { definition(rev), desired_config(rev), extraction_spec(rev), model refs, gpu allocation, policy }
```

- **Authoring paths, all equivalent**: GUI form → `POST/PATCH /engines/{id}`; `lem set` CLI; file import
  (`lem import file.toml`); or a commit pushed into the store. Every path ends in the same committed object.
- **Pull or push**: the server pushes a new bundle on commit; the bridge also pulls on connect, presenting its
  bridge name (§4.5). Either way the bridge validates against the definition schema **before** applying.
- **Persisted at**: `<bridge-state>/bridges/<name>/bundle.json` (canonical, atomic write + fsync),
  `…/bundle.prev.json`, `…/rendered.argv.json`, `…/wal/*.jsonl`. The copy is a *cache* and never edited on the
  bridge — git is authoritative, so a diverged cache is detected and reported as drift.
- **Boot policy**: bridge starts → loads its persisted bundle → launches the engine after `start_delay_s`
  **without waiting for the server**, so a pod restart is never gated on server availability.
- **Secrets stay references, also offline**: `bundle.json` never contains a resolved value — only
  `secret: <name>` or `env_file: <path>`. On boot the bridge resolves `secret: <name>` locally from a read-only
  mounted directory `<bridge-secrets>/<name>` (mode `0400`), so requirement 9 (self-sufficient offline boot) and
  requirement "no plaintext in git" hold at the same time instead of cancelling each other out.
- **A missing secret is a refusal, never an empty string**: no file for `secret: <name>` ⇒ `missing_secret`,
  reported as the state `waiting_for_secret` (not a crash-loop — the backoff would hide the one useful message),
  and it is the only thing the bridge waits for.
- **Rendered argv is redacted too**: `rendered.argv.json` and every status frame carry the reference, not the
  value. Values are additionally scrubbed from log records by the bridge itself, independent of whether the
  definition's `[redact.*]` rules happen to catch them.
- **`env_file` / secret paths are contained**: resolution is restricted to the configured roots
  (`<bridge-secrets>`, declared `env_file` dirs); escaping them is a validation error at commit, not a
  path-traversal surprise at spawn.
- **Update policy**: fetch new revision → validate → apply per the definition's `apply` policy — `hot`
  (reload call), `on_restart`, or `manual` (park it, show a badge, wait for a human).
- **Offline**: engine keeps running, logs buffer in the WAL, the persisted bundle stays. On reconnect the bridge
  replays by run id (idempotent, deduped by `(run_id, seq, update_idx)` — `seq` alone cannot key `\r`-update
  records that share it, §6.1) and the server reconciles revisions, reporting
  `bridge_behind`, `bridge_ahead` or `in_sync` per engine.
- **Integrity**: bundles are content-addressed (sha256) and the running revision is reported in every status
  frame, so "the GUI says X, the process runs Y" becomes a visible state instead of a mystery.

### 4.5 The bridge name — identity, multiplicity, addressing (requirements 15 + 16)

An engine *instance* is called a **bridge**, and the operator names it: `qwen4-eval`, `box1-fast`, `strata-3b-a`.
That custom name is the instance's identity and its address — not the definition name, not the model name.

- **Always displayed as three facts together**: `name · definition · model`, e.g.
  `qwen4-eval · strata · Qwen4-35B-A3B-UD-IQ4_XS` — in the GUI header, every history entry, every log record's
  header, CLI output and MCP answers. A reader never has to guess which of five identical qwen bridges they see.
- **Addressing**: `/engines/{name}`, `lem engine status --bridge {name}`, `engine://{name}/live`,
  `config.plan {bridge: "qwen4-eval"}`. `engine_id` in records *is* this name. Deep links and MCP resources
  resolve to the same objects as §8 and §12.2 — the name replaces the surrogate id.
- **Shape**: unique per namespace, lowercase slug `[a-z0-9][a-z0-9._-]{1,62}`, reserved words refused
  (`list`, `new`, `tune`). No auto-naming with a counter suffix: a name is chosen on purpose by a human or an
  agent, otherwise `engine-17` is just another anonymous instance.
- **Rename**: a rename is a commit, not an edit of history. The instance keeps an `aliases` list, old links keep
  resolving, and old run records keep the name they ran under — so renaming cannot rewrite what happened.
- **Multiplicity**: `(definition, model)` has **no** uniqueness constraint. Five bridges may run the same
  definition and the same model bytes at once, on one host or many; they differ only in the name and in what the
  allocator gave them. Nothing in the store, the log index or the allocator keys off definition+model — always the
  name.
- **Contention is not an identity problem**: duplicates collide only at the GPU (§9) and at the tune lease
  (§12.4), and both of those key on the bridge name too.

### 4.6 Crate layering — the HTTP layer is its own module (requirement 18)

Transport is a leaf, not the place where logic accumulates:

```
lem-http       routing, auth, serialisation, WebSocket framing, static UI  ← the only web-facing crate
   │ depends on ↓   (no *domain* crate depends on lem-http; the one exception is the
   │                `lem-server` composition root’s main(), which only wires, never holds logic)
lem-core       engines, bridges, revisions, run records, tune jobs, placement requests
lem-registry   the tool registry (§12.5): one table, rendered by every door
lem-store      git + artifact access
lem-allocator  fit math, ledgers, placement policy — used by the arbiter, testable alone
lem-arbiter    library only (§4.7): sole writer of that host's ledger — no bin of its own (§19)
lem-bridge     per engine (§4.2): depends on none of the server crates
lem            CLI + `lem mcp` + `lem up`, reaching lem-core through the same trait the HTTP handlers use
lem-proto      wire types shared by all of them (bundle, status frames, hello/assign, grants,
               tool records) — pure serde structs, zero logic; the only thing bridge and
               server hold in common, which is what makes §4.2's independence true (§19)
```

The rules that make the diagram true instead of aspirational:

- **`lem-http` holds no domain logic.** A handler decodes, calls exactly one `lem-core` entry point, encodes. No
  git access, no fit arithmetic, no store calls in a handler file.
- **Dependency direction is one-way.** `lem-core` and the crates below it never depend on `lem-http`; the CLI,
  the MCP shim and the tests reach `lem-core` directly, which makes "works over HTTP, broken from the CLI"
  unrepresentable instead of unlikely.
- **Web frameworks are banned outside `lem-http`** — `axum`/`hyper`/`tower` in a scoped `deny.toml`, so a
  framework cannot creep into a domain crate through a convenient helper. CI fails; nobody has to remember.
- **The transport is replaceable, the contract is not.** OpenAPI comes from the registry (§12.5), so a second
  transport is another leaf beside `lem-http`, not a rewrite of the core.

### 4.7 Multi-host operation and the per-host arbiter (requirement 19)

One server for the cluster, **one `lem-arbiter` per host**. VRAM and CPU cores are per-machine facts, and acting
as if they were globally consistent state is exactly how two engines get booked onto the same memory.

- **Who owns what.** The server owns desired state (git) plus the fleet view; each arbiter owns the **authority**
  over its own host's ledger. One writer per machine means no distributed lock to lose and no cross-node merge
  to resolve.
- **Placement is reserve → commit → release, with a TTL.** The server sends `reserve(bridge, need, policy)`; the
  arbiter answers a grant (`cards + UUIDs`, `cpulist`, the ledger row it came from, the estimate basis, an
  **epoch**) or a refusal carrying its numbers. Commit happens when the bridge reports the engine running under
  that grant; an uncommitted reservation expires and returns its VRAM and cores to the pool.
- **Epoch fencing.** Every arbiter restart bumps its epoch, and a bridge refuses to start under an older grant.
  Without this, an arbiter returning from a stale snapshot would re-hand-out cards that are already busy — the
  precise failure the ledger exists to prevent.
- **Locality before asking.** A host is only a candidate if it can actually read the model paths and mounts in the
  bundle, and matches `host = { match = { gpu = "a100", zone = "lab" } }`. "The weights live on the other node's
  NVMe" becomes a refusal naming the host, not a pod stuck in `ContainerCreating`.
- **Failure matrix.**

  | Lost | Effect |
  | --- | --- |
  | Server unreachable | nothing moves: bridges keep running, arbiters honour leases, **only new placements stop**. The UI is dark, the engines are not |
  | Arbiter unreachable | its host's ledger freezes; bridges there keep running (they boot from the cached grant, §4.4); new starts on that host are refused with `arbiter_unreachable` |
  | Host gone | its reservations expire with the TTL, affected runs are marked `host_lost`, the next start re-places elsewhere |
  | Both return | the arbiter rebuilds its ledger from live processes, the server reconciles, and any grant without a matching bridge is released — the ledger is derived from processes, never the other way round |

- **One device sampler.** The arbiter is the only reader of device-profiling counters on its host (§9.3).
  NVLink/PCIe counters and profiling metrics are device-exclusive or read-clear, so N bridges polling the same
  card would corrupt each other's readings and fight the driver; the arbiter reads once and publishes to all.
- **Artifacts stay local, the index is global.** A run's bytes live on the host that produced them, mirrored to
  the shared roots of §5.3; the server's index knows both, so opening a log resolves to a fetch from that node —
  or from the mirror after the node is gone for good.

### 4.8 Node agent, registration and central setup on k3s (requirements 9, 19, 21)

The aim is deliberately boring: **k3s learns about the fleet once, and never hears about an individual engine
again.** Everything after that is a commit.

**Three objects per cluster**

| Object | Role | Touched |
| --- | --- | --- |
| `lem-server` | control plane: git store, API, UI, scheduler-lite, the only listener | once |
| `lem-operator` | renders from the git store whatever cluster objects are needed; **no CRDs**, because git already is the API | once |
| `lem-node` DaemonSet | the node agent: the host's **arbiter** plus one supervised **bridge child** per engine placed on this host | once |

Adding a fifth engine is one commit and nothing else: the server asks that host's arbiter for a grant, the node
agent starts the bridge child for it. `kubectl` sees no new object — no Deployment, no ConfigMap, no Secret.

**Registration at startup (idempotent, no cluster access needed)**

1. Node agent boots → dials out (`HTTPS + WebSocket`, §15) → `hello{host_id, agent_version, build sha256,
   inventory_hash, bridges_running[]}`.
2. Server answers `assign{bridges: [{name, bundle_rev, grant, epoch}], policy_rev, heartbeat_s}`. A bridge name the
   server does not know is reported `unassigned` instead of started, so a leftover process is never mistaken for a
   managed one — and a bridge the server expects but the agent does not report becomes a visible `missing_bridge`.
3. The arbiter registers the host inventory (GPUs, topology, cores, PSI). A first-time host shows as `pending`
   until an operator or an agent labels it: auto-registration without approval would let any box holding a token
   join the allocation pool.
4. Bridges register as a **sub-report of the node agent** — one socket per node, and a bridge's identity is
   asserted by the agent that hosts it. Reconnects replay from the WAL with `(run_id, seq, update_idx)` dedup (§4.4).

**Enrolment and identity**

- `lem host enroll --name l40-1` prints the single command (or the DaemonSet values) a new node needs. The agent
  generates an ed25519 key locally, sends the public key, and the server issues a short-lived certificate bound to
  `host_id`, renewed on each reconnect — no long-lived static secret on a node.
- A reimaged node under the same DNS name is a **new identity**, which is the correct outcome: the old host's
  reservations expire with their TTL (§4.7) and its bridges reject grants signed for another node.
- Removing a host revokes its certificate, and a node agent presenting a revoked identity is an alert, not silence.

**What stays central — four "no"s**

| No | Why |
| --- | --- |
| No per-bridge YAML | the store holds desired state; a manifest per engine is a second place to be wrong |
| No ConfigMap or Secret for engine config | the bundle arrives over the authenticated channel and the bridge persists it (§4.4). A ConfigMap would fork git into a source of truth that survives a `git revert` |
| No kubeconfig in bridges or arbiters | they only talk to the server: zero RBAC for the data plane, and restarts are actions (§10) rather than `kubectl rollout restart` — which is how "no kubectl needed" (§13 M12) falls out for free |
| No container image per engine build | engines live in the mounted run tree, so a rollout is a file copy plus a child restart — the shape `strata_engine_deploy.sh` already proved on this fleet (§3) |

**The one honest cost, and the choice it forces**

With bridges as children of the node agent, a `lem-node` rollout restarts the engines it hosts.

| | Default (v1) | Opt-in for expensive-reload hosts |
| --- | --- | --- |
| How | the agent refuses to exit until every bridge reported `stopped` or hit its drain timeout, then the kubelet restarts the pod | the agent starts each engine as a detached scope (`systemd-run --scope` or a double-fork), so engines outlive the agent |
| Cost | an agent upgrade pays one model reload per engine | node-level process rights, plus engines that survive a manager which wanted them stopped: the drain becomes an explicit action, not an inherited one |
| Use | lab, dev, single-machine installs | hosts where a 55 GiB reload is not an acceptable upgrade price |

The default is the drain-on-restart behaviour; detaching is gated behind an explicit
`agent.detach_engines = true` in the node config, because "an engine the manager cannot stop" is a worse failure
than a slow rollout.

### 4.9 Without k3s: systemd hosts and single-box installs (requirement 22)

The contract between a machine and the control plane is the registration handshake of §4.8 — not Kubernetes. k3s
is one way to supervise a fleet; a systemd host is the same protocol with a different supervisor.

**Same three roles, three shapes**

| Shape | Server | Node agent | Engines |
| --- | --- | --- | --- |
| k3s fleet | Deployment | `lem-node` DaemonSet | children of the agent, drained on rollout (§4.8) |
| bare metal / VM | `lem-server.service` | `lem-node.service` — same binary, different role | systemd transient scopes started by the agent, or children where a reload is cheap |
| one box, no runtime | `lem up` | the same agent, in-process | children, supervised by the bridge |

`lem up` is affordable only because of §4.6: the node agent reaches `lem-core` through a trait, so a standalone
install calls it directly instead of over a socket — no HTTP, no TLS, no inbound port anywhere — while keeping the
same git store, the same arbiter, the same ledger and the same grants.

**Exactly one supervisor per engine**

If systemd owns the unit that runs the engine *and* the bridge retries that process, the two supervisors fight:
double restarts, doubled backoff, and two different answers to "who killed this". So ownership is declared, never
inferred by what happens to be installed:

- `supervision = "bridge"` (default): the bridge spawns and supervises the engine; systemd or the kubelet
  supervises only the agent. One kill produces exactly one restart, from the bridge.
- `supervision = "systemd"`: the agent starts each engine as a transient scope (`systemd-run --unit lem-<bridge>…`)
  and the **bridge adopts** the process through the definition's `pid_match` (§4.3) instead of owning it.
  `CPUAffinity=`, `MemoryMax=`, `TasksMax=` and `OOMPolicy=` become systemd's job — where they belong on a machine
  without a container runtime — and an agent restart costs no model reload, so §4.8's honest cost simply does not
  exist in this mode.
- `supervision = "k8s"`: the kubelet owns the pod, the bridge supervises the engine inside it, and the §4.8 drain
  rule applies.

The node reports its mode at registration, and the server refuses a combination that would leave an engine
unsupervised or supervised twice instead of quietly choosing one.

**What k3s actually gave, and what replaces it**

| k3s gives | Without it |
| --- | --- |
| Object store and a reconcile loop | the git store, plus the operator's rendering loop running against registrations instead of an API server |
| Node identity and labels | enrolment keys plus `labels = { gpu = "a100", zone = "lab" }` in `node.toml` (§4.8) |
| `Secret` objects | the read-only `0400` secret directory the bridge already resolves from (§4.4) |
| Device plugin handing out `/dev/nvidia*` | the device nodes directly — no plugin, no scheduler extension, no NVIDIA runtime |
| Image distribution | run-tree rollouts (`lem engine roll`), which were the plan anyway (§4.8) |
| Readiness and liveness probes | the definition's own probe config (§4.3), which is what a pod probe would have had to point at regardless |
| `kubectl` as the ops surface | `lem`, generated from the same registry as the GUI and MCP (§12.5) |

Mixed fleets are the normal case: a k3s node and a systemd-only host register through the identical handshake,
land in the same allocator and are placed by the same rules. Nothing in §5–§12 reads a kube API.

### 4.10 Runtime parameters — the third scope (requirement 23)

Argv and env are not the whole story. The live qwen4 setup is the clean counter-example: its `mode` is **not** a
start flag at all. It travels as a token inside a per-request protocol line written to the child's stdin
(`GEN_SP <mode> <max_new> <temp> … <ids_csv>`), one process serves many requests with different values, and the
measured spread is enormous — 109 → 585 tok/s between `nospec` and `hybrid` on one prompt. A model of the world
that knows only argv and env cannot set that, and — worse — cannot *record* it.

So a schema entry declares its scope, and request-scope entries declare how they arrive:

```toml
[[schema.request]]
name = "mode"
type = "enum"
values = ["hybrid", "dflash2", "nospec"]      # declared whitelist: no silent fallback
default = "hybrid"
delivery = "delegate"                        # what this engine really allows; see the table below
template = "GEN_SP {{ value }} {{ req.max_new }} {{ req.temp }} …"
observed_as = "event.req.mode"                 # how the engine proves what it used (§7)
tunable = true                                  # a sweep may walk these values (§12.4)
hot = true                                      # no restart, by construction
```

| `delivery` | Who sets the value | The manager's honest role |
| --- | --- | --- |
| `stdin_protocol` | the manager writes a control line to a child that accepts out-of-band commands | sets it, then verifies against the engine's own echo in the log |
| `openai_body` | a field inside the request body — standard (`temperature`, `seed`) or a vendor extension (`top_k`, `min_p`, `cache_prompt`) — on an OpenAI-compatible route | settable **when the manager is the client** (probe, benchmark, tune job); for third-party traffic it degrades to observation, exactly like `caller_supplied` |
| `http_control` | an engine control endpoint (vLLM and llama.cpp both have shapes of this) | sets it, then re-reads the endpoint to confirm |
| `caller_supplied` | the client, per request — the manager is not in the request path (§2) | **records only**: pulls the value from the log stream via `observed_as`, and never claims to have set it |
| `env_restart` | not per-request: it is a bundle value that needs a restart | sets it through the normal §10 path |
| `delegate` | an engine-side wrapper that owns the per-request choice (its own stdin, its own protocol) | records and ranks it, and shows no control for it — the wrapper's env at spawn is the only lever the manager has |

Three consequences, which is why this is a scope and not a footnote:

- **Traceability gains a dimension.** A run record carries the configured runtime defaults (`runtime_params`) and
  separately the observed values (`observed_runtime_params`, derived per §7). Two runs with byte-identical argv and
  env can differ fivefold in throughput; if the record cannot say which `mode` ran, requirement 3 is quietly unmet.
- **No silent fallback, ever.** The engine above maps any unrecognised value to `hybrid` without a word. The
  definition declares `values`, the store rejects an out-of-enum value at commit, and a run whose observed value is
  missing or unexpected raises `runtime_param_unobserved` instead of assuming the default. A log that silently lies
  is worse than no log.
- **Explicit stays visible.** The current config sets the mode explicitly although it equals the default, on purpose
  (the fleet's CHANGELOG says exactly that). Entries like that are marked `explicit = true`, so an engine-side
  default flip later shows up as a real diff, not as an invisible behaviour change.

**Who is the direct parent decides what "set" can mean.** In the qwen4 shape the `GEN_SP` line is written by
`qwen4_fast_bridge.py`, which is the direct parent of the inference child — the manager's bridge spawns the
*wrapper*, not the child that owns that stdin. Writing protocol lines into a grandchild's stdin is not available,
so the truth for this engine is: `mode` is settable at spawn through the wrapper's env (the existing
`QWEN4_BRIDGE_MODE`, i.e. `env_restart`), changeable per request only by whoever the wrapper lets change it, and
**always observable** from `[bridge] gen mode=…`. That is a fine outcome — recorded honestly as `caller_supplied` —
but it is a different promise from "the manager can switch modes", and the definition says which one it is. Where a
wrapper exposes no control surface and per-request switching matters, the supported answer is a declared
`delivery = "delegate"`: the wrapper owns the choice, the manager records it and can rank its effects, and nothing
in the UI pretends to control it.

**How this is spelled elsewhere in the ecosystem (checked against current upstream docs).** There is no
OpenAI-standard field for engine-internal decoding. What actually exists:

| Kind of control | Reality |
| --- | --- |
| Sampling and length | standard `Chat Completions` body fields: `temperature`, `top_p`, `stop`, `max_completion_tokens`, `seed`, `presence_penalty`, `frequency_penalty`, `logit_bias` |
| Sampling beyond the spec | vendor extensions in the *same* body: `top_k`, `min_p`, `repeat_penalty` / `repetition_penalty`, `ignore_eos`, `n_predict`, `cache_prompt`, `samplers`, `grammar` — llama.cpp and vLLM document these as ordinary extra fields, and clients pass them via `extra_body` |
| "Work harder / cheaper" | `reasoning_effort` and `service_tier` — the closest mainstream precedent for a behavioural hint, and still a policy knob rather than an internal |
| Output shaping | `response_format` (standard) alongside vLLM's structured-output fields and llama.cpp's `grammar` |
| Speculative decoding | llama.cpp: **server startup flags** — `--spec-type` taking `draft`, `draft-eagle3`, `draft-dflash`, `draft-mtp`, `ngram-cache`, `ngram-simple`, `ngram-map-k`, `ngram-map-k4v`, `ngram-mod`, mixable, with per-implementation `--spec-ngram-*-size-n`, `--spec-ngram-*-size-m` and `--spec-ngram-*-min-hits`. vLLM sets speculation at engine start too. Neither offers a per-request "draft model versus n-gram lookup" switch |

`GEN_SP <mode> <max_new> <temp> <top_p> <top_k> <seed> <pres> <freq> <min_p> - <ids_csv>` is therefore a **local
protocol, not a standard** — but its field list maps almost one-to-one onto the names above, which is what makes it
declarable:

| `GEN_SP` token | OpenAI / common spelling |
| --- | --- |
| `max_new` | `max_completion_tokens` (llama.cpp: `n_predict`) |
| `temp` | `temperature` |
| `top_p` | `top_p` |
| `top_k` | `top_k` (beyond-spec extension) |
| `seed` | `seed` |
| `pres` | `presence_penalty` |
| `freq` | `frequency_penalty` |
| `min_p` | `min_p` (beyond-spec extension) |
| `-` | positionally omitted; the JSON equivalent is an absent key |
| `ids_csv` | prompt as token ids: `prompt: [ids]` on a completions route, with llama.cpp's `token: true` |
| `mode` | **no standard equivalent.** The nearest real thing is llama.cpp's start-time `--spec-type`, so per-request switching is engine-specific — which is exactly why `delivery = "delegate"` exists |

Two consequences that make the generic case cheaper to build than the special one:

- **A canonical vocabulary, spelled per engine.** The manager knows one name per concept (`max_tokens`,
  `temperature`, `top_p`, `top_k`, `min_p`, `seed`, `presence_penalty`, `frequency_penalty`, `repeat_penalty`,
  `stop`, `grammar`, `reasoning_effort`, plus engine-native names), and a definition maps each to the engine's own
  spelling and shape — `body.temperature`, `body.top_k`, a `GEN_SP` position, a query parameter, a header. One GUI
  and one tune vocabulary for every engine, with the engine's native spelling shown next to it, because "which field
  did you actually set?" is the first question in a bug report.
- **The manager sets a per-request value by becoming the client — not by proxying.** A probe or a benchmark
  workload (§12.4) issues real OpenAI-compatible requests carrying the declared extra fields, so a sweep can
  compare `mode` values honestly: the manager set them because it sent the traffic, and the engine's own log
  confirms which one ran. For traffic the manager did not generate, the same fields keep `caller_supplied`
  semantics — observed, attributed, never claimed. That is also why staying out of the request path (§2) costs
  nothing here.

A tune job therefore **measures** request-scope parameters unless the engine declares a settable delivery, and the
report says which of the two it got: "the ladder shows `hybrid` ahead" (an observation over caller-supplied values)
and "we swept `mode` and applied `hybrid`" (an action) are different claims with different consequences.

## 5. Versioning model (git as the source of truth)

One git repository per **namespace** (default: one per host cluster, `lem/manager`). Layout:

```
interface/tools.json                        # tool registry, rendered to CLI/MCP/OpenAPI/docs (§12.5)
definitions/<name>/definition.toml          # engine-independent-of-instance, revisioned
bridges/<name>/                             # <name> = the bridge's custom name (§4.5) — the path IS the address
├── desired.toml                            # the ONLY mutable file for this bridge instance
├── history/
│   ├── index.jsonl                         # one line per run, appended by the server
│   └── runs/<run-id>/meta.json             # what ran, when, where, on which GPUs
├── artifacts/
│   └── <run-id>/engine.jsonl.gz            # committed for keep=true runs only (§5.3)
└── notes/                                  # operator findings, "this revision is the good one"
```

`desired.toml` holds `definition = { name, revision }`, identity (`id`, `host`), the argv/`args` map, an `env`
map, `model` reference, `gpus` request, restart/unload policy, and a `revision` field the server maintains.

### 5.1 Commit rules

- Any GUI/API mutation → **one commit** with `engine_id` (= the bridge name), actor, free-text reason, and `Lem-Revision: <16 hex>`.
- **A definition edit is also one commit**, tagged `Lem-Definition: <name>@<rev>`, and the server lists the
  engines that must be re-pushed or restarted because of it — a schema change is an operational event.
- Env values are committed **as written**. A secret is stored as `env_file: <path>` or `secret: <name>`, never
  plaintext; plaintext never enters git, the API response, or the log.
- **Run record commit**: on start, append `history/index.jsonl` with a record binding
  `run_id ↔ config_rev ↔ definition_rev ↔ runtime_params ↔ engine build sha256 ↔ model sha256 ↔ GPUs ↔
  started_at`, plus `observed_runtime_params` once the run produced them (§4.10).
- **Run close commit**: on stop, append `exit_code`, `ended_at`, crash class, artifact reference. Full log bytes
  go into git only for `keep=true` runs (§5.3).
- No force-push, no history rewrite, no rebase. Branch = environment, tag = released config.

This is what makes requirement 3 true: a log line is identifiable because its run id is in a commit whose parent
chain contains exactly the config **and the extraction spec** that were in force for it.

### 5.2 Why the definition revision belongs in the run record

Logs are interpreted, not raw-only: level, error-ness and metrics all come from rules that get improved over
time. Recording `definition_rev` per run makes it possible to (a) re-render an old run with newer rules as an
explicit re-parse, and (b) know whether "no errors in that run" was true or just an older regex. The raw line is
always stored, so re-parsing is safe and never loses information.

### 5.3 Log growth

Logs are kept always (requirement 3 says *always*, not *until it is inconvenient*):

- Hot: local JSONL on the bridge, rotated by size, gzipped.
- Indexed: server keeps line offsets per run plus the extracted structured events; the index is rebuildable from artifacts.
- In git: **every** run's `meta.json`, both revisions, and the **sha256 of its artifact**. Raw log bytes never
  enter git (§15) — the clone stays seconds-fast at any retention, and an artifact is immutable by construction,
  because its file name *is* its hash.
- `keep = true` therefore means **never garbage-collected**, not "committed": pinned, annotated or crashed runs,
  `first_good`/`first_bad` transitions, and every run a tune job scored with. Everything else is collected after
  `retention_days`.
- **The price of that trade, paid on purpose**: requirement 3 promises logs *forever*, and one artifact directory
  is one disk failure away from breaking it. So `keep = true` artifacts are mirrored to a second root
  (`artifact_mirrors`), verified by hash on read and after mirroring, and a run whose artifact cannot be found
  stays visible as `artifact_missing` — never silently an empty log.

Locked in §15: content-addressed external store, referenced from git by sha256 (no git-lfs, no log blobs).

## 6. Log timestamps at ingest (requirement 8)

The bridge is the **only** place a line enters the system, so ordering is decided once, at ingest:

1. Read raw bytes → split on `\n`; honour `\r` rewrites — a same-line carriage-return update (progress bars,
   tput redraws) becomes an `update` event with the same `seq` instead of 400 log lines.
2. Assign `ingest_ts` (UTC RFC 3339, ms), `mono_ns`, and a per-run monotonic `seq`. `seq` is the tie-breaker;
   `ingest_ts` alone is not trusted for ordering.
3. Ask the extraction spec (§7) whether the line carries a native timestamp; if yes store `ts_native` and the
   matched format name, and use `ts_native` for display and range queries.
4. If no rule matched, the effective timestamp is `ingest_ts`, recorded as `ts_source: "ingest"`.
5. Never rewrite the engine's text: store `raw` plus derived fields, so rules can improve without losing bytes.

Also at ingest: a line-length cap with an explicit `[truncated N bytes]`, a hard cap per run (`max_log_bytes`)
with rotation, and a **gap marker** — if the reader produced nothing for `heartbeat_s`, emit
`{"level":"gap","idle_s":N}`, so a silent 40 s during a 55 GiB model load is visible rather than looking like a
dead log. Every record carries `run_id`, `engine_id` (= the bridge name), `config_rev`, `definition_rev`, `seq`,
`ingest_ts`, so an exported or committed log still self-describes its provenance. **Clock discipline:**
`ingest_ts` assumes NTP-disciplined hosts (cross-host views from M10 on depend on it); `seq` remains the
ordering authority when a host's clock lies.

## 7. Declarative log & metric extraction (requirements 10 + 11)

One spec, evaluated by the bridge (cheap subset, per line, in rule order) and re-evaluated by the server on
re-parse. The full vocabulary:

| Block | Purpose | Expressible as |
| --- | --- | --- |
| `[timestamp.<name>]` | recognise native timestamps | `regex` with named groups, or `format` layout, `at = "start" \| "anywhere"`, `tz`, `date_from` |
| `[level.<name>]` | map text → level | `regex`, `value_map = { "WARNING" = "warn" }`, `default_level` |
| `[field.<name>]` | pull typed fields out of a line | `regex` named groups, `key_value = true` for `k=v` runs, `json_path` for JSON logs, `type` |
| `[error.<name>]` | what counts as an error | `any_of` regexes, `unless` regexes, `require_level`, `sticky_s` (fold a traceback into one event) |
| `[event.<name>]` | lifecycle facts | regex → named event, e.g. `model_loaded`, `oom`, `engine_crash`, with captured `fields` |
| `[metric.<name>]` | numbers to plot | `regex` + `capture` + `name`, or `metrics_format = "prometheus"` with a `select` list, `unit`, `role` |
| `[noise.<name>]` | drop or fold repetitive spam | `dedupe_prefix` + `collapse_within_s`, `ignore_regex`, `sample_every_n` |
| `[redact.<name>]` | keep secrets out of logs | `replace_regex` → `"[redacted]"`, applied before forwarding and before committing |
| `[multiline]` | join stack traces / wrapped lines | `continue_when` regex (indent, `Caused by:`), `max_lines` |

Example, real-shaped:

```toml
[timestamp.native]
regex = '^(?P<date>\d{4}-\d{2}-\d{2}) (?P<time>\d{2}:\d{2}:\d{2})'
at = "anywhere"

[timestamp.hhmmss]
regex = '^(?P<stamp>\d{2}:\d{2}:\d{2}\.\d{3})'
format = "%H:%M:%S%.3f"
date_from = "run_start"          # engine prints time only ⇒ the date comes from the run's start day

[level.default]
regex = '\b(?P<level>DEBUG|INFO|WARN|WARNING|ERROR|FATAL)\b'
value_map = { WARNING = "warn", FATAL = "error" }
default_level = "info"

[error.oom]
any_of = ['CUDA\d out of memory', 'short of GPU memory', 'std::bad_alloc']
event = "oom"

[event.model_loaded]
regex = 'loaded in (?P<seconds>\d+\.\d+) s'
fields = { seconds = "float" }

[metric.vram]
regex = 'VRAM usage: (?P<used_gib>\d+\.\d+) / (?P<total_gib>\d+\.\d+)'
name = "vram_used_gib"
unit = "GiB"
role = "gauge"

[noise.progress]
dedupe_prefix = "load: "
collapse_within_s = 5

[event.req]                          # a per-request value the engine itself reports (§4.10)
regex = '\[bridge\] gen mode=(?P<mode>\w+)'
fields = { mode = "string" }
```

**The authoring affordance is what makes "no code" tolerable in practice:** the definition editor has a
*preview* pane. Paste lines, or use *capture N lines from the running engine*, and the UI shows the parse result
per line (timestamp source, level, fields, which rules matched) before anything is committed. On commit the
server can **replay the new spec against the last run's stored raw lines** and diff "before vs. after" — so a
regex change gets reviewed like a code change, without being code.

**Coverage floor, not a nice-to-have:** if nothing matches, the line is still stored, timestamped, searchable and
counted. Extraction is an enhancement; it can never be the reason a log line is lost.

**Pattern safety, because these rules are user input on a hot path.** Only finite-automata engines are allowed
(§15), so a search is linear in `pattern size × line length` for *any* pattern, however pathological. Three
concrete bounds make that real instead of rhetorical: a compiled-size limit per rule (`size_limit`, bounding
`m`), the §6 line-length cap (bounding `n`), and `earliest(true)` through `regex-automata` for the iterator
calls, whose worst case is otherwise `m·n²`. A rule that exceeds a limit is refused at commit with the number
that broke — not discovered while an engine is pushing 400 MB/s of output through a bridge.

## 8. URLs and GUI

Routes (SPA, all state in the URL, every view linkable and shareable). `{id}` is the bridge's **custom name**
(§4.5); every engine view's header shows `name · definition · model` side by side:

```
/                       overview: engines × hosts × GPUs, anything red on top
/engines
/engines/{id}
/engines/{id}/live      log tail + telemetry, follows a run, "pause" stops following
/engines/{id}/config    form from the definition schema; env table; diff before commit
/engines/{id}/history?since=&until=&run=
/engines/{id}/history/{rev}
/engines/{id}/runs/{run_id}     log of one run, its config, its GPUs, its exit
/engines/{id}/compare?from=&to=
/models/{model_id}
/hosts/{host}/gpus
/hosts/{host}/metrics   device + host counters: power, clocks and throttle reasons, PCIe/NVLink, dram_util, RAPL
/definitions
/definitions/{name}     schema, probe, extraction spec, preview pane, which engines use it
/engines/{id}/tune      tunable surface, objectives, budgets, the sweep in progress
/tune/{job_id}          one job: actor, candidates, revisions, numbers, noise floor, promote button
/search?q=              log search across runs
```

GUI musts, all reachable by URL: live status with per-engine state (`stopped`, `starting`, `ready`, `draining`,
`crash-loop`, `unloaded`), GPU view per engine and per host, config editor with schema validation and
**pre-commit diff**, history browser with revision graph, log viewer with a per-line timestamp-source indicator
(`native` vs `ingest`) and jump-to-run, load/unload/restart buttons behind a confirm step that shows the plan,
and a definition editor with the extraction preview of §7.

The tune view (§12.4) is what keeps agents supervisable from the same place they act: it shows which actor started
the job, the search space it was given, every candidate as a link to its own run, the measured noise floor, and a
single **promote** button that turns the winner into an ordinary config commit. An agent's work is reviewed in the
GUI exactly like a human's, because it *is* a human-visible sequence of commits and runs.

Deep links carry the anchor the user needs to come back to: a line number, a byte offset, or a `ts=` filter, so
"look at this error" is one paste.

## 9. Compute allocation, telemetry and load/unload: GPU VRAM, CPU cores, SMT

Requirements 6, 16 and 17: the **server**, not the operator, decides where a bridge lands — GPU memory and CPU
cores alike. Placement is one decision, written as one commit and reported as one plan. The numbers themselves
live with the **arbiter of the host** (§4.7): it is the only writer of that machine's ledger, and the server asks
it and commits the answer.

### 9.1 GPU placement (requirements 6, 16)

- **Inventory** per host from NVML / AMD SMI / sysfs, plus CPU/NUMA/RAM. Reported by the bridge, cached by the
  server, with a `stale` flag; UUIDs are the stable identifier, bus ids are not. The vendor libraries are reached
  through `libloading` (a dlopen of `libnvidia-ml` / the AMD equivalent), which is what keeps the no-cgo, no-libc
  build of §15 true; when no library is present, the bridge falls back to `nvidia-smi -x -q` and sysfs and marks
  the inventory `degraded` instead of pretending the numbers are complete.
- **Request** in `desired.toml` asks for memory and a sharing rule, not a card:
  `gpus = { vram_mib = 14000, placement = "any" }`. Alternatives: `placement = "exclusive"`, `"pin"` with uuids,
  `"host"` with a host id, and `count = 2` when a model has to span cards.
- **Free-VRAM search**: the server asks every candidate host, and each **arbiter answers from its own per-card
  ledger** of `measured_used + reserved (placed, not yet loaded) + safety_margin` — one writer per machine, so two
  concurrent starts cannot read the same free memory twice. Inside a host, cards are ranked by real headroom, then
  topology (same socket/NUMA first), then least disturbance to bridges already placed there; across hosts the
  server ranks by label match, model-path visibility and the answers it received (§4.7). No operator picks a GPU
  unless they asked to pin one.
- **Need is measured, not guessed**: weights at their quant + KV cache for the configured context per slot +
  graph/buffer reserve + the observed peak of previous runs of the same model. First run uses the estimate with a
  `first_run_uncertain` margin; a 3B model's number comes out small enough that co-location is the natural
  outcome, never a special case.
- **Several bridges/models per GPU is first-class**: a card's ledger has **many owners**, not one. Two 3B bridges,
  a 3B beside the leftovers of a big model, a small model beside an idle one — all accepted. `exclusive` is
  something a model requests, not the default.
- **Packing stays honest**: after each run the observed peak replaces the estimate for that
  `(model, config_rev, runtime_params)` — a different `mode` earns its own peak (§4.10) — and a bridge that peaked
  above its estimate gets its reservation raised. Nothing is
  packed into a card whose *observed* headroom is negative.
- **First runs share a card one at a time**: at most one `first_run_uncertain` load may be in its warmup phase on
  a given card; a second bridge that would land there waits for the first `model_loaded` (or its failure) and is
  then re-placed against the now-measured reservation. Without this single flight, two bridges of the same model
  each assume the card is theirs and both OOM — the one way a measured allocator can still be wrong twice. The
  flight is per `(model, quant, context class)`, bounded by `first_run_wait_s` (afterwards: refuse, naming the
  active first run), and it never waits behind a tune lease — the lease wins, the other bridge plans elsewhere.
- **A server restart survives in-flight reservations.** From M7 the ledger already exists, while §4.7's
  arbiter machinery lands only at M10 — so the v0 server applies §4.7's doctrine early: after a restart
  it **reconstructs reservations from live bridge reports before its first placement** (the bundle
  carries the grant, §4.4; bridges report `starting`/`ready` with their grant on reconnect). An
  engine mid-load stays booked and never shares its card with a fresh placement because the server
  forgot (review B3, option C; §15 *Ledger continuity (v0)*).
- **Refusal is arithmetic and actionable**: need, per-host free VRAM after reservations, where it almost fit,
  and the knobs — smaller context, fewer layers on GPU, `count = 2`, another host, unload a pinned bridge by name.
- **Placement is visible**: the chosen card set, the ledger row it came from, and estimate vs. observed live on
  the bridge page and in the run record, so "why is it on GPU 1" has an answer with numbers.
- **Multiplicity**: identical bridges (same definition, same model bytes) are independent placements; the custom
  name (§4.5) distinguishes them in the ledger, the UI, the log header and the deep link.
- **`load`**: put the model in memory/VRAM and be ready before the first request; report the seconds it took,
  captured as the `model_loaded` event of §7 — a measured number, not a guess.
- **`unload`**: graceful drain → release → keep idle or stop, per policy. Always reversible, always a history event.
- **Contention**: the server serialises unload/load across bridges sharing a card and refuses a load that would
  evict one marked `pinned`; a tune job's lease (§12.4) is what stops a sweep from re-placing its own bridge
  mid-run.

### 9.2 CPU cores and SMT (requirement 17)

Same ledger shape as the GPU, with one difference: cores are exclusive by default, since CPU threads are not a
pool the way VRAM is.

- **Inventory** per host from sysfs topology (`online`, `core_id`, `thread_siblings`, `package`, NUMA node),
  plus the cgroup/cpuset mask, isolated cores and the OS reserve. Reported by the bridge next to the GPU
  inventory, cached by the server with the same `stale` flag.
- **Request** in `desired.toml`: `cpu = { cores = 16, ht = "no" }`. **`cores` always counts logical threads** —
  exactly the length of the list handed to `taskset -c` — so the number cannot mean two things and matches what
  the engine itself counts as threads. `ht` decides how those threads land on physical cores:

  | `ht` | 16 requested | Meaning |
  | --- | --- | --- |
  | `"no"` | 16 threads on **16 distinct physical cores** | one sibling per core; the throughput-safe reading |
  | `"yes"` | 16 threads on as few as **8 physical cores** | both siblings of a pair, if permitted |
  | `"prefer"` | 16 threads, siblings used only when physical cores run out | scarcity answer, not a policy |
  | `"any"` | 16 threads wherever they fit | allocator picks, and reports which |

  Absent `ht` ⇒ the definition default; `cores = 0` ⇒ no affinity at all. **The count is the operator's decision;
  the cores are the server's.** The GUI and MCP show both readings (`16 threads on ≥16 physical cores`), because
  `cores = 16` on a 16-thread SMT host means something else again under `ht = "yes"`.
- **HT policy**: sibling pairs come from topology. `no` hands out one thread per physical core. `yes` / `prefer`
  may hand out sibling threads — but only when (a) the host policy `allow_ht` is on **and** (b) the definition
  claims `threads_on_ht` (SMT-safe) or the operator explicitly set it on an instance. Without both, the allocator
  refuses to hand out siblings instead of silently halving throughput.
- **Free-core search**: per-core ledger of
  `measured_busy (from /proc/stat plus non-managed processes seen pinned there) + reserved by placed bridges + os_reserve_cores`.
  Candidates are ranked by NUMA/socket proximity to the bridge's GPU placement, then least disturbance to other
  bridges, then core-id order so the result is predictable and diffable between revisions.
- **Joint placement**: GPU first, then cores on the socket/NUMA node where the GPU landed — locality matters when
  the engine's threads touch host memory beside the card. If that socket cannot supply `cores`, the plan says so
  and offers the knobs: allow HT, fewer cores, a GPU on the other socket, or another host.
- **Enforcement**: `launch.affinity = "taskset"` ⇒ the bridge prepends `taskset -c <cpulist>` to argv;
  `"self"` ⇒ the bridge calls `sched_setaffinity(0, mask)` before exec via `rustix` — a raw syscall, no libc, no
  `taskset` binary needed inside a container; `"cpuset"` ⇒ the pod's cgroup cpuset is set and the bridge verifies
  what it inherited. The
  **applied mask is reported back** and compared with what the server sent: a container that silently inherited a
  wider mask becomes drift, not a hidden assumption.
- **Observation**: per-core CPU time of each bridge, its actual thread count against its allocated cores, and load
  spread across its own cores. `threads_overshoot` fires when an engine spawns more threads than it was given;
  `skew` fires when one core carries most of the load. "16 cores but 3 threads" becomes visible instead of a
  mystery.
- **Change semantics**: `cores` and `ht` are never hot. A placement change is a commit plus a planned restart, in
  the same plan that shows drain time and the rollback — nothing grows or shrinks live.
- **Refusal is arithmetic**: "needs 16 physical cores, host `l40-1` has 22 free, but only 11 on socket 1 beside
  CUDA1" — with the knobs, never a silent cross-socket placement. A physical-core shortage is named as exactly
  that, with `ht = "prefer"` offered as the way to satisfy the same count on fewer cores.

### 9.3 Resource telemetry: what is actually measurable (requirement 20)

Measurable — yes. The part that needs care is *who is allowed to read which counter*, because several are
device-exclusive, device-global, or simply do not exist per process. Assuming otherwise produces dashboards that
look precise and are wrong.

| Counter | Where it comes from | Scope | Reader | Honest caveat |
| --- | --- | --- | --- | --- |
| VRAM used | NVML `GetMemoryInfo` / `GetComputeRunningProcesses`; AMD `mem_info_vram_used` | device and process | bridge | the per-process number is what the §9.1 ledger is built on |
| SM utilisation | NVML `GetProcessUtilization` where permitted, else `GetUtilizationRates` | process, else device | bridge if per-process works, otherwise arbiter | on a shared card the device number is the **max** over engines, never a sum |
| GPU power, energy | NVML `GetPowerUsage` / `GetTotalEnergyConsumption`; `hwmon power1_average`, `energy1_input` | device | arbiter | energy is cumulative joules: store the raw counter, derive watts server-side |
| Clocks + throttle reasons | NVML `GetClockInfo`, `GetCurrentClocksThrottleReasons` | device | arbiter | this is the difference between "slow config" and "power-capped host" |
| PCIe throughput | NVML `GetPcieThroughput` (rx/tx), replay counter | device, per link | arbiter | no per-process breakdown exists; attribute to the bridges holding that device |
| NVLink throughput | NVML `GetNvLinkUtilizationCounter`, DCGM link fields | per link, i.e. per GPU pair | arbiter | exists only on NVLink systems; some counters are read-clear, so one reader is mandatory |
| GPU memory bandwidth | profiling metrics (`dram_active`) through the profiling module / DCGM | device | arbiter, exclusive | `GetMemoryUtilization` is a deprecated percent-of-time — never label it bandwidth |
| CPU time per core / per process | `/proc/stat`, `/proc/<pid>/stat`, per-task stat | core and process | bridge (its own) and arbiter (everyone else) | the unmanaged remainder is what §9.2's free-core search actually needs |
| CPU package power | RAPL `/sys/class/powercap/intel-rapl:N/*`; AMD `power1_input` and family equivalents | socket and uncore/DRAM domains | arbiter | there is **no per-core power**; per-core CPU time is the attribution basis, and the label says so |
| Host memory pressure | `/proc/meminfo`, PSI `/proc/pressure/*` | host | arbiter | PSI is usually the real explanation for "the load took forever" |

Three rules make that table operable:

- **One sampler per GPU, and it is the arbiter.** Profiling-class counters, and in practice NVLink/PCIe counters,
  are device-exclusive or read-clear. N bridges reading the same card would corrupt each other's values and fight
  the driver, so the bridge reads only process-scoped facts and the arbiter publishes device facts once.
- **Every series carries scope and source.** A sample is `{scope: process|device|link|host|socket, bridge?,
  device_uuid?, link?, source: nvml|amdgpu|sysfs|rapl|proc|engine_metric|log, value, unit, ts}`. The UI puts the
  scope in the legend and never adds up device-scope series — mixing "my engine" and "this card" on one axis is
  worse than having no chart.
- **Hardware series live beside the §7 log metrics**, tagged by `source`. That is what makes the interesting
  question one view instead of two tools: `tokens/s` (log or `/metrics`) against `watts` and `dram_active`
  (device), per `config_rev` — the evidence for "8 % faster and 30 % thirstier".

**Consequence for placement: headroom is multi-axis.** VRAM is not the only scarce resource, and a packer that
counts only memory will happily stack four 3B engines on one card until they starve each other for bandwidth.
The arbiter's ledger therefore carries, per card: `vram_mib`, `power_w` (cap minus observed steady draw),
`dram_util` (observed `dram_active` where the hardware exposes it) and the NUMA/PCIe locality cost — each with
the same *measured beats estimated* rule as §9.1. A `need` may state `power_w` and `dram_share` explicitly; when
it does not, the arbiter derives both from that model's history and marks the grant `derived`, so an estimate
never looks like a measurement.

**Volume.** 1 Hz per device by default (tunable), 10 Hz for the cheap process-scoped ones. The arbiter keeps a
ring buffer, so a short server outage costs no samples; long-term series are downsampled to one-minute
means/min/max, and the raw series lands in the same content-addressed artifact store as the logs (§5.3),
referenced from the run record.

## 10. Applying config changes

Two paths, both explicit in the UI:

1. **Hot apply** for args marked `hot` — the bridge calls the engine's reload endpoint, as declared in `actions.toml`.
2. **Restart apply** otherwise — the plan shows drain time, reload cost and the exact rollback (`git revert` of
   the revision, then restart), following Strata's `runtime.restart` semantics (`wait_s` ≠ how long the owner
   takes; `last_teardown_s` is information, never a bound).

The rendered argv/env is reported back by the bridge and compared with what the server sent; a mismatch is a
`drift` event, surfaced on the engine page instead of being swallowed.

## 11. The "no engine code" rule, and its honest limits

Rule: **no engine name appears in core code.** CI enforces it — a grep for known engine identifiers over `src/`
fails the build, and every engine-specific fixture in tests comes from `definitions/`.

Escape hatches, ordered by preference, all of them still declarative:

| Need | Declarative answer |
| --- | --- |
| Weird argv ordering / repeated flags | argv template with `each args` / `repeat` in the definition |
| Health or load state the engine only prints | `probe.toml` regex over a captured log window, or `[event.*]` |
| Load/unload with no API | `actions.toml` → signal (`SIGUSR1`), or restart plus a warm-up request |
| A value the engine wants as a file | `env_file` / `write_file` step in the definition (path + content template, plain substitution only, contained paths) |
| Metrics the engine has no endpoint for | `[metric.*]` regex over stdout |
| Something genuinely unparseable today | Store raw. It stays timestamped, searchable and attributable; add the rule later — a config commit, not a release |

**One template grammar, everywhere.** The same restriction covers `launch.args`, `env_file` and `write_file`:
substitution is a plain key lookup against the validated schema (`{{ cfg.<key> }}`, `{{ env.<key> }}`, and for
request templates `{{ value }}` and `{{ req.<key> }}` — §4.10) plus
exactly one structural construct, `{{ each <key> }}` for a validated list. Loops, conditionals, filters,
arithmetic and function calls are rejected by schema validation at commit time — not discovered at 3 a.m. by a
bridge that has to host a language. That boundary is the whole difference between "renders argv from data" and
"embeds an interpreter", and §4.3's example is written to stay inside it.

Accepted consequence: an engine that needs bespoke logic is **not supported in v1**. It is recorded in
`docs/UNSUPPORTED.md` with the reason, rather than paid for with a plugin API. If more power is ever needed, the
decision point is a sandboxed expression language inside the bridge, deliberately scoped — and that becomes a
plan, not a patch.

## 12. Agent interface: MCP plus one executable, self-describing tool surface (requirements 12–14)

`lem-mcp` is a thin facade over the HTTP API the GUI and CLI already use. No capability exists only behind MCP,
and nothing that arrives through MCP skips validation, revision checks, the plan/execute split or the git commit.

### 12.1 Transport, identity, roles

- **Streamable HTTP** with a scoped bearer token for a shared server; **stdio** as an optional local one-shot on
  the same machine — the precedent is Strata's `terminal/tools/strata_mcp.py`: one file, standard library only,
  useful before anything is installed.
- Every agent gets a **named actor id**. Anything it causes carries `Lem-Actor: mcp:<actor>` plus the job id in
  the commit message and in the event log, so history always answers "who did this" the same way for a human and
  for a model.
- Roles, in increasing reach: `observer` (read tools) → `tuner` (read + plan + tune jobs within a budget) →
  `operator` (direct apply within policy). Default for a freshly issued agent token: `tuner`.

### 12.2 Tool surface

| Group | Tools | Notes |
| --- | --- | --- |
| Read | `hosts.list`, `engines.list`, `engine.status`, `config.get`, `definition.get`, `gpu.inventory`, `runs.list`, `run.get`, `logs.search`, `metrics.get`, `metrics.host` | No side effects. This is most of what an agent needs to answer "why is it slow?" |
| Plan | `config.plan`, `restart.plan`, `load.plan`, `unload.plan`, `tune.plan` | Returns diff, predicted change flags, drain/reload cost, exact rollback, and a short-lived single-use **review token** |
| Apply | `config.apply`, `engine.restart`, `engine.load`, `engine.unload` | Requires the token **and** `if_config_rev` / `if_definition_rev` (optimistic concurrency, as Strata's protocol uses `if_profile_revision` / `if_source_sha256`). A stale token is refused, never retried blindly |
| Tune | `tune.start`, `tune.status`, `tune.stop`, `tune.report`, `tune.apply_best` | §12.4 |
| Evidence | `run.evidence`, `compare.revs` | Two revisions with their logs and numbers side by side |
| Probe | `request.probe` | Sends one real request to the engine with parameters from the canonical vocabulary (§4.10). This is how the manager can *set* a request-scope value without proxying traffic: it becomes the client. Counted against budgets, attributed to the calling actor, and recorded as a run with its observed parameters |

MCP **resources** mirror the URLs 1:1 — `engine://<id>/config`, `engine://<id>/live`, `engine://<id>/history`,
`run://<run_id>/log`, `host://<host>/gpus` — so a deep link and a resource resolve to the same object.
MCP **prompts** cover what operators keep pasting into assistants: `diagnose-crash`, `explain-slowdown`,
`shrink-to-fit-gpu`, `compare-two-revisions`. Each prompt template injects the relevant resources, so the agent
starts from evidence rather than from a guess.

### 12.3 Why the read side is unusually good here

Because §7 already turns raw lines into levels, errors, events and metrics, an agent gets structured answers
instead of a log dump: *"the last run emitted 3 `oom` events, `vram_used_gib` peaked at 23.6, the load took
214 s"* — and every such answer carries `run_id`, `config_rev`, `definition_rev`, which is a working deep link a
reviewer can open to check the claim. Uncertainty stays visible: an engine with no metrics endpoint reports
`metrics_format = "none"`, so the agent is told what cannot be known rather than being handed an empty number.

### 12.4 Auto-tune: the agent proposes, the server executes

The sweep runs as a **server-side job**, not as an agent firing N restarts by hand:

1. `tune.plan` — objective, search space, budget. Refused if the space names anything not marked `tunable` in the
   definition schema, or any combination the GPU fit check (§9) rejects.
2. `tune.start` — creates the job and takes a **lease** on the engine: one tuner at a time; a second request gets
   the live job id back rather than joining a queue.
3. Per candidate: render config → commit → run → measure → record. Each candidate is an ordinary run with its own
   `run_id`, `config_rev` and artifact, so a tune job is nothing but a list of normal, comparable runs — there is
   no second-class "experiment" data to explain later.
4. `tune.status` streams `candidate i/n`, current best, budget spent — enough for the agent to stop early.
5. `tune.report` returns ranked candidates with the objective value, confidence (repeat count vs. measured noise),
   the log evidence behind each number, and the exact command that promotes the winner.
6. `tune.apply_best` promotes it as a plain config commit with `Lem-Actor: mcp:<actor>` — which is why a
   machine-tuned production engine looks exactly like a human-tuned one in history, diff included.

**The search space is data, which is what bounds it.** `min`, `max`, `step`, `type` from §4.3 plus
`tunable = false` as the default for everything that must not be swept: the exe, file paths, secrets, GPU
requests. An agent cannot invent a flag the schema does not declare, because the config it submits is validated
against that schema before it becomes a commit. Request-scope parameters (§4.10) join the space wherever the
manager can be the one asking: a `stdin_protocol` or `http_control` delivery, or an `openai_body` field that the
job's own probe and benchmark requests carry. Purely caller-supplied values stay measurement-only — a sweep may rank
their observed effect, and the report labels that as measurement rather than as an applied change.

**Guardrails belong to the server, never to the prompt** (all declarable per engine and per agent):

| Knob | Why it exists |
| --- | --- |
| `max_candidates` | bounds cost per unit of information |
| `wall_clock_budget_s` | a model load costs minutes; a sweep must not outlive its usefulness |
| `min_between_restarts_s` | protects RAM/VRAM and anyone else using that GPU |
| `stop_on_error_events` | a candidate that OOMs ends the branch, not the afternoon |
| `max_concurrent_jobs` per agent + host | one misbehaving agent cannot take the fleet |
| `refit_check_each_round` | GPU state changes while a sweep runs |
| `apply = "manual"` on production engines | the job then ends at a proposed commit, and a human promotes it |

**Keeping the numbers honest (anti-Goodhart):**

- A job pins the extraction-spec revision it scored with, and stores it in the report. Two jobs scored under
  different rules are marked **non-comparable**, not averaged.
- An agent may not edit `extract.toml`, `[metric.*]` or `probe.toml` of the engine it is tuning inside its own
  job. Metric and probe definitions change through review, by a different actor than the tuner.
- An objective must be one of: a declared `[metric.*]`, a declared `probe` value, a measured hardware counter
  (§9.3) — including ratios such as `tokens/s per W`, which is the question a sweep is usually really asking —
  or a declarative benchmark
  suite stored in the repo (`bench/`: workload, prompts, repeat count, timeout — the same shape as Strata's
  benchmark protocol). Free-form "make it faster" is not an objective.
- The **noise floor** is measured, not assumed: the job re-runs the current config at the start and at the end,
  and an improvement smaller than that span is reported as *no change*.
- A report always names the host, GPU set, engine build sha256, `other_engines_running`, and what was not
  measured. A better number on a colder box or an idle machine is not a win, and the report cannot hide that.

### 12.5 One place, MCP optional (requirement 14)

MCP is a *rendering*. The **tool registry** is the truth: one table of tool records — `name`, `description`,
JSON Schema input, output schema, `mutating`, `cost_class`, `requires_role`, `example` — and every door renders
that same record: CLI subcommand and help, MCP `tools/list`, `tools.json`, OpenAPI, and `AGENTS.md`.

Repo ↔ install mapping: the registry **code** is the source, `interface/tools.json` is its committed *rendering*
in the store, and install lays out `<install>/share/lem/tools.json` beside the generated `AGENTS.md`, `TOOLS.md`
and `tools/<name>` — default prefix `$HOME/.local`, system prefix `/opt/lem`. CI regenerates the rendering and
fails unless it is byte-identical to `lem tools list --json` **and** to MCP `tools/list` (M8 in §13).

Canonical location, one folder an agent can be pointed at and nothing else:

```
<install>/bin/lem                     one static binary, also on PATH
<install>/share/lem/AGENTS.md         what each tool does, when to use it, what it costs, what it refuses
<install>/share/lem/tools.json        machine-readable surface — identical payload to MCP tools/list
<install>/share/lem/TOOLS.md          the same table as prose, for agents that only read files
<install>/share/lem/tools/<name>      one generated wrapper per tool (parse argv, call the API, print JSON)
<install>/share/lem/skills/<name>/    optional skill folder: SKILL.md + wrapper, for assistants that load skills
```

Discovery and invocation, all stable and machine-readable:

| Need | Command |
| --- | --- |
| list | `lem tools list --json` |
| inspect one | `lem tools describe tune.start --json` |
| call | `lem engine status --bridge qwen4-eval --json` |
| generic call | `lem tools run engine.status '{"bridge":"qwen4-eval"}'` |
| preview a write | `lem config apply --bridge qwen4-eval --file c.toml --dry-run --json` → diff, cost, rollback |
| capabilities | `lem info --json` → `schema_version`, `manifest_hash`, role, remaining budget, writes allowed? |
| shell completion | `lem completions bash` (also zsh, fish) |
| no binary at all | `GET /.well-known/lem-tools.json`; `lem tools export --format md` |
| self-bootstrap | `lem agent bootstrap --target agents-md` writes the pointer file into the agent's own project; `--target mcp-config` prints the MCP entry instead |

**The contract that makes a script trustworthy to call blind**, because an agent that has to guess will guess wrong:

- `--json` on every command; NDJSON for streams; no ANSI escapes when stdout is not a TTY.
- Stable exit codes: `0` ok, `2` usage, `3` precondition failed (e.g. `if_config_rev` mismatch), `4` refused by
  budget or lease, `5` transport, `6` engine-side failure.
- Errors are records, not prose: `{"ok":false,"error":{"code":"stale_review","message":"…","hint":"re-run config.plan"}}`
  — the `hint` is written for the caller that has to recover from it.
- `--idempotency-key` on mutating calls, so a retried tool call cannot restart an engine twice.
- `--cursor` pagination, UTC RFC 3339 timestamps, `seq` ordering exactly as §6.
- Limits are named when they bite: a refusal says which budget, from which policy, and what would satisfy it.

Two properties worth stating on their own:

- **The manifest is versioned in the store.** `interface/tools.json` is committed next to the configs, so "which
  interface did that agent have on 2026-12-20?" is answerable, and `manifest_hash` in every response turns a
  client/server mismatch into a loud error instead of a silently missing tool.
- **Wrappers and docs are generated, never hand-written.** `tools/<name>`, `AGENTS.md`, `TOOLS.md`, the MCP
  surface and OpenAPI all come out of the registry; CI regenerates them and fails on a diff. Nobody fixes a tool
  by editing its documentation.

## 13. Milestones

Each milestone maps to a phase file with its own scope and dependencies — see
[§13.1](#131-phase-plan); M0 and M1 are executed together as Phase 1, every other milestone is one phase.
Milestones ship in two **release trains** (decided 2026-12-29): **v0 — single host = M0–M9 (P1–P9)**:
engines, GUI, history, allocation, MCP agents, auto-tune — a fully usable manager on one machine;
**v1 — fleet = M10–M13 (P10–P13)**: multi-host, telemetry, deployment shapes, hardening. Trains are
shipping decisions; the dependency DAG in §13.1 stays the contract.

| # | Deliverable | Acceptance |
| --- | --- | --- |
| **M0** | Spike: bridge-shaped line reader over a real Strata log, git record for one run (§18) | Every line has `seq` + `ingest_ts`; native timestamps detected purely from a spec file; run record commit links log ↔ config_rev ↔ definition_rev; 400 `\r` updates on one line produce one `seq` with `update` events; `qwen4-eval-a` and `qwen4-eval-b` run side by side on one definition and model with no path, index or status collision |
| **M1** | Config store: `definition.toml` + `desired.toml`, commit-on-change, revision ids, revert | Edit 3 args + 2 env vars + 1 extraction rule; `git log` explains each change |
| **M2** | Bridge v1: bundle receive + persist + validate, spawn/supervise/stop, JSONL logs, WAL replay, telemetry | Server offline 5 min: engine unaffected, bridge boots from its persisted bundle, no log loss, replays on reconnect |
| **M3** | Extraction engine (§7) + preview + re-parse-and-diff | A new `error.oom` regex is authored, previewed, committed and re-run over a past run without touching bridge code; a per-request `mode=` field is extracted as an event and lands in the run record's observed runtime params (§4.10); *previewed* here means the CLI `extract preview` — the GUI preview pane ships with M4 |
| **M4** | API + web UI: overview, engine page, live view, config form from schema, deep links | Every view openable by URL and reproducible in a fresh browser |
| **M5** | Definitions for Strata, llama.cpp, vLLM, generic `exec` | One GUI, four engines, **zero commits touching `src/`**; `exec` needs only a command line plus a schema |
| **M6** | History: revision graph, diff, run timeline, log search, compare | Answer "which revision first showed the OOM, and what changed since the last one that did not?" |
| **M7** | Compute allocator (§9): free-VRAM packing, CPU cores + SMT, load/unload | Three 3B bridges co-locate on one card; two bridges with the same definition and model run under different names; a bridge launched under `taskset -c` reports the exact mask it got; a 16-core request beside a GPU on a socket with 11 free cores is refused with the socket named; a `count = 2` start is refused with the reason when VRAM is short |
| **M8** | Tool registry + MCP facade (§12, §12.5): read tools, plan/execute writes, resources, CLI render, scoped tokens, `Lem-Actor` audit | An agent answers "why did it crash this morning?" with `lem` alone and again over MCP; `tools.json` and `tools/list` are byte-identical; every write it made is a commit with its actor id |
| **M9** | Auto-tune jobs (§12.4): search space from `tunable`, budgets, engine lease, report, `apply_best`, request-scope sweeps via `request.probe` | A tuner lifts decode tok/s ≥ 10 % on a dev engine inside a stated budget, each candidate a committed run; a second concurrent tuner is refused with the live job id; `mode` is swept by requests the manager itself sent where delivery allows, and reported as measured-only where it does not (§4.10) |
| **M10** | Multi-host (§4.7): per-host arbiter with reserve/commit/release, TTL leases, epoch fencing, host labels, model-path filtering | Two nodes place bridges concurrently with no double-booking; killing the server leaves every engine running and refuses only new placements; a bridge refuses a grant from an arbiter with a stale epoch instead of starting on busy cards |
| **M11** | Resource telemetry (§9.3): one device sampler per host, process/device/link/socket scopes, multi-axis headroom in the ledger | A bridge page shows its own VRAM and CPU time next to device power, clocks and throttle reasons, PCIe/NVLink throughput and host package power, each labelled with scope and source; a co-located pair is refused or moved because of measured `dram_util`, not because of VRAM alone |
| **M12** | Deployment targets (§4.8, §4.9): k3s (server, operator, node-agent DaemonSet) **and** systemd hosts **and** single-box `lem up`, with host enrolment | The same bundle starts the same engine on a k3s node and on a systemd-only host; adding a 5th engine is one commit and zero new k8s objects; a machine with no container runtime reaches a working manager in ≤ 30 min; `supervision` is declared, and a doubly-supervised or unsupervised engine is refused at registration |
| **M13** | Hardening: secret handling, log caps + rotation, retention, drift detection, auth tokens (human + agent), docs | Fresh machine → working manager in one script, ≤ 30 min (the same timed CI drill as M12's — run once, cited in both) |

Each milestone ends with a demo against a **real** engine under real load, not a mock.

### 13.1 Phase plan

The milestones are executed as 13 phases, one file each. A phase file states its scope, what it takes
from earlier phases, what later phases take from it, its acceptance, and an exit checklist — the edges
below are written **on both ends**: here once in full, and in every phase file as its own
`Depends on` / `Required by` links back to this index and across to the other phase files.

| # | Phase file | Milestone | Depends on (hard) | Needed by (direct) |
| --- | --- | --- | --- | --- |
| P1 | [PLAN-01 · Spike & config store](PLAN-01-spike-and-config-store.md) | M0 + M1 | — | [P2](PLAN-02-bridge-v1.md), [P3](PLAN-03-log-extraction.md), [P8](PLAN-08-tool-registry-mcp.md) |
| P2 | [PLAN-02 · Bridge v1](PLAN-02-bridge-v1.md) | M2 | [P1](PLAN-01-spike-and-config-store.md) | [P3](PLAN-03-log-extraction.md), [P4](PLAN-04-http-api-and-gui.md), [P7](PLAN-07-allocator-gpu-cpu.md), [P10](PLAN-10-multi-host-arbiter.md), [P12](PLAN-12-deployment-targets.md) |
| P3 | [PLAN-03 · Log & metric extraction](PLAN-03-log-extraction.md) | M3 | [P1](PLAN-01-spike-and-config-store.md), [P2](PLAN-02-bridge-v1.md) | [P4](PLAN-04-http-api-and-gui.md), [P6](PLAN-06-history-and-search.md), [P8](PLAN-08-tool-registry-mcp.md), [P9](PLAN-09-auto-tune.md), [P11](PLAN-11-resource-telemetry.md) |
| P4 | [PLAN-04 · HTTP API & GUI](PLAN-04-http-api-and-gui.md) | M4 | [P1](PLAN-01-spike-and-config-store.md), [P2](PLAN-02-bridge-v1.md), [P3](PLAN-03-log-extraction.md) | [P5](PLAN-05-engine-definitions.md), [P6](PLAN-06-history-and-search.md), [P7](PLAN-07-allocator-gpu-cpu.md), [P8](PLAN-08-tool-registry-mcp.md), [P9](PLAN-09-auto-tune.md), [P10](PLAN-10-multi-host-arbiter.md), [P12](PLAN-12-deployment-targets.md) |
| P5 | [PLAN-05 · Engine definitions](PLAN-05-engine-definitions.md) | M5 | [P4](PLAN-04-http-api-and-gui.md) | [P8](PLAN-08-tool-registry-mcp.md), [P9](PLAN-09-auto-tune.md), [P13](PLAN-13-hardening-and-docs.md) |
| P6 | [PLAN-06 · History, diff & search](PLAN-06-history-and-search.md) | M6 | [P4](PLAN-04-http-api-and-gui.md), [P3](PLAN-03-log-extraction.md) | [P8](PLAN-08-tool-registry-mcp.md), [P9](PLAN-09-auto-tune.md), [P13](PLAN-13-hardening-and-docs.md) |
| P7 | [PLAN-07 · Allocator: GPU, CPU, SMT](PLAN-07-allocator-gpu-cpu.md) | M7 | [P4](PLAN-04-http-api-and-gui.md), [P2](PLAN-02-bridge-v1.md) | [P9](PLAN-09-auto-tune.md), [P10](PLAN-10-multi-host-arbiter.md), [P11](PLAN-11-resource-telemetry.md), [P12](PLAN-12-deployment-targets.md) (soft) |
| P8 | [PLAN-08 · Tool registry & MCP](PLAN-08-tool-registry-mcp.md) | M8 | [P1](PLAN-01-spike-and-config-store.md) (registry seed), [P4](PLAN-04-http-api-and-gui.md), [P5](PLAN-05-engine-definitions.md), [P6](PLAN-06-history-and-search.md) | [P9](PLAN-09-auto-tune.md) |
| P9 | [PLAN-09 · Auto-tune jobs](PLAN-09-auto-tune.md) | M9 | [P7](PLAN-07-allocator-gpu-cpu.md), [P8](PLAN-08-tool-registry-mcp.md), [P3](PLAN-03-log-extraction.md), [P5](PLAN-05-engine-definitions.md), [P6](PLAN-06-history-and-search.md) | [P13](PLAN-13-hardening-and-docs.md) |
| P10 | [PLAN-10 · Multi-host arbiter](PLAN-10-multi-host-arbiter.md) | M10 | [P7](PLAN-07-allocator-gpu-cpu.md), [P2](PLAN-02-bridge-v1.md), [P4](PLAN-04-http-api-and-gui.md) | [P11](PLAN-11-resource-telemetry.md), [P12](PLAN-12-deployment-targets.md), [P13](PLAN-13-hardening-and-docs.md) |
| P11 | [PLAN-11 · Resource telemetry](PLAN-11-resource-telemetry.md) | M11 | [P10](PLAN-10-multi-host-arbiter.md), [P7](PLAN-07-allocator-gpu-cpu.md), [P3](PLAN-03-log-extraction.md), [P4](PLAN-04-http-api-and-gui.md) | [P12](PLAN-12-deployment-targets.md), [P13](PLAN-13-hardening-and-docs.md) |
| P12 | [PLAN-12 · Deployment targets](PLAN-12-deployment-targets.md) | M12 | [P10](PLAN-10-multi-host-arbiter.md), [P11](PLAN-11-resource-telemetry.md), [P2](PLAN-02-bridge-v1.md), [P4](PLAN-04-http-api-and-gui.md) | [P13](PLAN-13-hardening-and-docs.md) |
| P13 | [PLAN-13 · Hardening & docs](PLAN-13-hardening-and-docs.md) | M13 | all of P1–P12 | — |

```mermaid
graph LR
  P1[P1 spike+store] --> P2[P2 bridge v1] --> P3[P3 extraction] --> P4[P4 API+GUI]
  P4 --> P5[P5 definitions]
  P4 --> P6[P6 history+search]
  P4 --> P7[P7 allocator]
  P5 --> P8[P8 registry+MCP]
  P6 --> P8
  P7 --> P9[P9 auto-tune]
  P8 --> P9
  P7 --> P10[P10 arbiter]
  P10 --> P11[P11 telemetry]
  P11 --> P12[P12 deployment]
  P9 --> P13[P13 hardening]
  P12 --> P13
```

How to read the order:

- **Status (2026-12-30):** [P1](PLAN-01-spike-and-config-store.md) is **closed** — the spike was
  lifted into the workspace (`ba5cffe`), three review rounds landed fixes (`0b95990…aecebad`), and
  `verify.sh` runs all 22 §13-M0/M1 checks green incl. `cargo deny check`, including the two-door registry identity and a demo over a real
  3961-line Strata log (29 native timestamps detected purely from the spec, 488 metrics, zero
  false-positive errors).
- **The table and the phase files are the contract; the diagram shows the load-bearing edges only**
  (e.g. P3→P9 and the P1→P8 registry-seed edge are in the table but not drawn).
- **Release trains (decided 2026-12-29):** v0 =
  [P1](PLAN-01-spike-and-config-store.md)–[P9](PLAN-09-auto-tune.md) (single-host product; closed by
  P9's demo + docs pass), v1 = [P10](PLAN-10-multi-host-arbiter.md)–[P13](PLAN-13-hardening-and-docs.md)
  (fleet). The cut is DAG-clean: every v0 phase depends only on v0 phases.
- **Canonical order is P1 → P13 in number order; the DAG is what binds.** Where they disagree, the edges win.
- **Parallel windows:** after [P4](PLAN-04-http-api-and-gui.md), phases P5, P6 and P7 touch different
crates and can run in parallel. [P8](PLAN-08-tool-registry-mcp.md) waits for P5 **and** P6 because its
acceptance asks real questions about real engines' real history.
  [P11](PLAN-11-resource-telemetry.md) cannot start before [P10](PLAN-10-multi-host-arbiter.md)
  (the arbiter is the one device sampler), and
  [P12](PLAN-12-deployment-targets.md) only after both.
- **Soft edges** (marked in the table) are review-time constraints, not start blockers — e.g. the
  [P12](PLAN-12-deployment-targets.md) supervisors must not fight the
  [P7](PLAN-07-allocator-gpu-cpu.md) applied masks, but P12 can begin while that is only known.
- Every phase ends with its §13 demo (real engine, real load) before a dependent phase starts on top of it.
- Crate and binary joins follow §18/§4.6/[§19](#19-appendix--repo--binary-layout): `lem-http` + the
  `lem-server` bin at [P4](PLAN-04-http-api-and-gui.md), `lem-arbiter` (lib) + `lem-node` (bin) at
  [P10](PLAN-10-multi-host-arbiter.md), `lem-operator` (bin) at [P12](PLAN-12-deployment-targets.md).

## 14. Working agreements

- Engine-agnostic means the core has **no engine knowledge at all**: definitions are data, loaded, validated, versioned.
- **No mutating action without a plan step; no plan step without a printed rollback.**
- Everything visible in the GUI exists in the API and in the CLI.
- The bridge's persisted bundle is a cache; git is authoritative. Any divergence is drift, and drift is reported.
- Logs are append-only artifacts; git is append-only history. Neither is edited after the fact.
- Secrets stay out of git, out of argv when the definition can use a file instead, and out of log records via `[redact.*]`.
- Raw log bytes are never lost to a parsing rule.
- No agent-only capability: every MCP tool is an API route, every agent write is a commit with `Lem-Actor: mcp:<actor>`, and an agent's token can do nothing its role does not already allow a human to allow.
- The tool registry (§12.5) is the single source. CLI help, MCP `tools/list`, `tools.json`, OpenAPI and `AGENTS.md` are generated from it; CI regenerates and fails on a diff, so nobody fixes a tool by editing its documentation.
- Identity is the bridge name, never `(definition, model)`: two bridges that look alike are still two bridges, and `engine-17` is not a name.
- Placement is one decision with one report: GPU VRAM and CPU cores are allocated together, justified by ledger rows, committed together and verified by the bridge (masks, reservations) rather than assumed.
- The objective is never in the tuner's hands: extraction rules, probes and metric definitions change only through review, and a tune job records the rule revision it was scored with.
- Stack and transport are already locked (§15); the bridge stays one static binary either way.
- No backtracking regex engine anywhere in the dependency tree (`cargo-deny`), and every extraction rule carries a compiled-size limit — a user pattern must never be able to cost more than linear time (§7, §15).
- `lem-http` is a leaf: framing, auth and serialisation only. A domain crate that imports a web framework, or a handler that touches git or the allocator, fails CI (§4.6).
- Ledger authority is per host (one arbiter, one writer); git authority is singular (the server). Nodes never write git (§4.7).
- Device counters are read by exactly one process per device — the arbiter. A bridge that samples NVML device fields fails review, not production (§9.3).
- A metric series states its scope and its source. Device-scope values are never summed as if they were per-bridge (§9.3).
- Cluster objects are rendered from git by the operator and never hand-edited; bridges and arbiters hold no kubeconfig and read no ConfigMap for engine config (§4.8).
- One node contract — the §4.8 registration handshake — with several supervisors: k8s, systemd, or in-process. Nothing in §5–§12 reads a kube API (§4.9).
- Exactly one supervisor per engine: either the bridge spawns it, or systemd owns the unit and the bridge adopts it through `pid_match` — never both (§4.9).

## 15. Locked decisions (v1)

Settled so M0 can start on Monday. Reversing one of these is a plan change with a reason, not a patch.

| Decision | Value | Why |
| --- | --- | --- |
| Stack | Rust everywhere — server, bridge, CLI and `lem mcp` in one Cargo workspace; release targets `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, no libc, no C toolchain in the pod image | The static-small-binary constraints of §4.2 are Rust's home ground, GPU inventory works through `libloading` (dlopen) without cgo, and affinity is a raw syscall via `rustix` — while the one-language rule §12.5's single registry depends on stays intact |
| Regex engine | Finite-automata only: `regex` on the server, `regex-lite` in the bridge; `fancy-regex` and any backtracking engine blocked by `cargo-deny` | Operator-supplied patterns run per line on a hot path, so linear time is a safety property, not a preference (§7). `regex-lite` buys the bridge its size and compile budget at a speed cost the ingest path can pay |
| Observed-state store | Pure-Rust embedded store (`redb` first, `sled` as fallback); no bundled SQLite | `rusqlite` would compile C and pull a C toolchain into every cross-build, for a store that is rebuildable cache data (§4.1) |
| Transport | HTTPS + WebSocket, the server is the only listener; no broker required | A bridge that needs a broker configured is a bridge that fails at 3 a.m. in a way nobody sees. The fleet's `nats-server` stays possible, never required |
| Artifacts | Content-addressed external store `artifacts/<sha256[0:2]>/<sha256>.jsonl.gz`; git holds sha256 + metadata, never raw log bytes | Clone stays fast at any retention, artifacts become immutable by construction; the cost is an explicit backup duty (§5.3) |
| Bridge granularity | One bridge per engine instance | Identity is the bridge name (§4.5); one process owning N engines would need N lifecycles, N WALs and N names, and one crash would take N engines down |
| SMT | Two keys required: `threads_on_ht = true` in the definition **and** `allow_ht = true` in host policy | Same rule as every risky capability: nobody gets to be optimistic alone (§9.2) |
| Interface | One registry, rendered; MCP is a subcommand (`lem mcp`), not a separate deployable | §12.5's whole claim is that exactly one description of the interface exists — a third binary to keep in step would contradict it |
| Core meaning | `cpu.cores` = logical threads, `ht` decides the physical spread | A count that can mean two things is a bug waiting in every config (§9.2) |
| Layering | HTTP/transport is its own crate (`lem-http`), a leaf above `lem-core`; nothing depends on it, and web frameworks are banned everywhere else | "Works over HTTP, broken from the CLI" is a bug class that should be unrepresentable, and transport mixed into domain logic is how it becomes normal (§4.6) |
| Allocation authority | One arbiter per host owns that host's ledger (reserve → commit → release, TTL, epoch fencing); the server owns desired state and is the sole writer of git | VRAM and cores are per-machine facts: one writer per node answers them without distributed consensus, and one writer for history keeps git conflict-free (§4.7) |
| Telemetry sampling | NVML / AMD-SMI through `libloading`, plus sysfs, RAPL and PSI; **one reader per device, and it is the arbiter**. DCGM is an optional extra source, never a dependency | Profiling and link counters are device-exclusive, so per-bridge sampling would race the driver; and a DCGM requirement would break the single-box "working manager in ≤ 30 min" install (§9.3, M11) |
| Deployment shape | k3s gets three objects: `lem-server`, `lem-operator`, and a `lem-node` DaemonSet (arbiter + bridge children). No CRDs, no per-bridge manifests | The cluster should learn about the fleet once. Git is already the API, so a CRD or a manifest per engine only adds a second source of truth (§4.8) |
| Node contract | The control plane speaks only the node-agent protocol of §4.8. k3s, systemd and a single-process `lem up` are three ways to *run* that agent, never a requirement | Requirement 22 and the ≤ 30 min single-box install both break the moment "k8s is how you get in" leaks into the design (§4.9) |
| Engine supervision | Declared per host: `bridge` (default: bridge spawns and supervises), `systemd` (agent starts a scope, bridge adopts), `k8s` (kubelet owns the pod) | Two supervisors for one process means double restarts and two stories about who killed it; zero supervisors means a zombie engine that still holds a grant (§4.9) |
| Parameter scopes | Three, declared per entry: `arg`, `env`, `request` — with a per-engine `delivery` for the last one, including the honest "recorded, never set" modes (`caller_supplied`, `delegate`) | The qwen4 `mode` moves decode from 109 to 585 tok/s and exists only on the request path, owned by a wrapper that is the child's direct parent. Pretending parameters live in argv and env only would make such a run unattributable (§4.10) |
| No inference proxy | The manager stays out of the request path (v1). Per-request values are set only through a control channel, or on requests the manager itself issues as a client (§4.10); everything else is observed | Becoming a proxy buys control nobody asked for, adds a latency hop and a failure mode to production inference, and would fork the truth about a request away from the engine's own log (§4.10) |
| Request vocabulary | One canonical name per concept (`max_tokens`, `temperature`, `top_p`, `top_k`, `min_p`, `seed`, `presence_penalty`, `frequency_penalty`, `repeat_penalty`, `stop`, `grammar`, `reasoning_effort`), mapped per engine to its own spelling and shape | No OpenAI field exists for engine-internal decoding, and every engine spells its extensions differently; a GUI and a tuner need one vocabulary, with the native name visible beside it (§4.10) |
| M2–M3 test transport | A **dev-only loopback harness** — authenticated socket, JSONL frames — stands in for the server until `lem-http` lands at M4; never shipped, deleted endpoint-for-endpoint by M4 | M2's acceptance needs a server that can *go offline* before the HTTP crate exists, and §4.6 keeps WS framing inside `lem-http` — the harness keeps that ordering true instead of quietly moving M4 earlier (review A1) |
| MCP stdio path | `lem mcp` (stdio) reaches the core entry point **in-process** on the same machine (M0: `lem-store`); the HTTP facade is the remote door — §12's “facade over the API” governs remote access | One rule resolves the §12-vs-§18 ambiguity: M0's direct-to-store shim is not a deviation, it is the local case of the rule (review C2) |
| Ledger continuity (v0) | A server restart **reconstructs** VRAM/core reservations from live bridge reports (bundles carry the grant, §4.4; bridges report state incl. `starting` with their grant on reconnect); no placement before one full report round of registered bridges. No separate ledger persistence until M10 brings TTL/epoch with the arbiter | The ledger exists from M7 but its §4.7 safeguards land at M10 — reconstructing from processes is that same doctrine applied early, so in-flight reservations survive a server crash and P10 only moves the logic, not invents it (review B3, option C) |

## 16. Open questions

1. **Extraction grammar size**: keep the §7 table as the fixed vocabulary, or add a small expression language for conditions (`when level == "warn" and seconds > 60`)?
2. **Definition governance**: can anyone commit a definition, or must a definition change pass an explicit `review` state before bridges receive it — the plan/execute pattern applied to data?
3. **Hot reload reach**: how many target engines actually support it, or is restart-with-fast-reload good enough?
4. **Model files**: manage weights too (download, dedupe, hash, pin) or only reference existing paths in v1?
5. ~~**Naming**~~ — **decided 2026-12-29**: `lem` is the CLI/product name (the `lem-*` crate and
   service names already assume it); `LLM Engine Manager` stays the repo/descriptive name.
6. **Tuner reach**: should a tune job be allowed to change `gpus`/`cpu` or the model reference, or only args/env marked `tunable` in v1?
7. **Tool folder for sandboxes**: `$HOME/.local/share/lem`, `/opt/lem`, or a read-only mount into the agent's sandbox — and do per-tool skill folders earn more than one shared `AGENTS.md`?
8. **Co-location cap**: a hard maximum of owners per card, or purely VRAM-driven packing (which could put ten 3B bridges on one card and hurt latency)?
9. **Rename policy**: aliases kept forever, or retired after a grace period?
10. **CPU oversubscription**: strictly exclusive cores, or an opt-in `sharing = "share"` for busy hosts (two bridges dividing one core set)?
11. **Artifact durability**: how many mirror roots, on what media, and who is told when a `keep = true` artifact fails its hash check (§5.3)?
12. **Arbiter packaging**: DaemonSet pod, systemd unit, or both — and does it co-locate with the first bridge pod on a node?
13. **Model distribution**: does the manager copy weights to a host that lacks them (question 4), or is a host that cannot see the path simply un-placeable in v1?
14. **Counter contention**: when a node already runs `dcgm-exporter` or the NVIDIA device plugin, who owns the exclusive profiling module — do we detect it and degrade to non-profiling counters, or refuse to sample?
15. **Series retention**: 1-minute aggregates forever plus raw series for `keep = true` runs, or a shorter raw window for everything?
16. **CRDs anyway?** the operator renders from git — is there a real case where a `Bridge` CRD beats a commit, e.g. a platform team that insists on owning `kubectl`?
17. **Detached engines (§4.8 opt-in)**: `systemd-run --scope` or double-fork reparenting, and who reaps an orphan scope after a node agent crash?
18. **Standalone install (`lem up`)**: wire the node agent to the core in-process (one binary, no TLS, fastest) or over a loopback socket (closer to a real fleet's code path, slightly heavier)?
19. **`stdin_protocol` in v1?**: implement writing control lines to a child's stdin now, or ship declare-and-record first (observe `mode` from the log, never set it) and add the write path the moment a real engine needs it?
20. **Probe traffic**: should manager-issued `request.probe` requests count as real traffic — keeping the engine off `idle_unload`, appearing in throughput metrics, and consuming KV-cache slots — or be tagged separately in both places?

## 17. First concrete step

[M0](PLAN-01-spike-and-config-store.md) — scoped as Phase 1 together with M1 — one afternoon, no
scaffolding. The directory the spike lives in is sketched in §18 and placed in this repo by §19 — it
deliberately is not scaffolding, just the few paths the checks below touch.

1. Take one existing deployment config (`strata-<model>.json`) and its `.log`.
2. Write the bridge line reader against the live stdout of that engine; emit JSONL with `seq` + `ingest_ts` + `ts_native` + `ts_source`.
3. Describe that engine in **one** `definition.toml` + `extract.toml` pair — including its mixed timestamp formats, its OOM wording and a VRAM metric.
4. Push the bundle to the bridge (give it a name, `qwen4-eval`), persist it, kill the server, restart the bridge, and confirm the engine returns from the cached copy.
5. `git init` the store, commit the definition and the config, commit the run record referencing the JSONL by sha256.
6. Prove the two failure cases: an engine that writes no timestamps at all, and a log that goes silent for 60 s.
7. Expose the store through a three-tool registry — `engines.list`, `config.get`, `logs.search` — and render it twice: as `lem` subcommands with a `tools.json` beside them, and as MCP `tools/list`. Answer the same real question about that run through both doors, before any write path exists. If the two descriptions ever differ, the registry is wrong.

If step 6's output is pleasant to read afterwards, the rest of the plan is worth building.

## 18. Appendix — M0 spike layout

*Status: historical — the spike lived at `m0-spike/` until Phase 1 lifted it into the workspace
(`ba5cffe`); the tree below records what M0 was, not what the repo looks like today (§19.1).*

The smallest tree that still exercises the two claims the rest of the plan depends on: *a run is attributable to
a committed config* and *one registry serves both doors*. Nothing here is scaffolding to keep.

```text
m0-spike/
├── Cargo.toml               # one workspace: CLI, bridge, registry, store
├── .cargo/config.toml       # musl target + static linker flags
├── deny.toml                # cargo-deny: no backtracking regex engine (§7, §15)
├── crates/
│   ├── lem/                 # CLI: engines.list, config.get, logs.search  +  `lem mcp` (stdio shim)
│   ├── lem-bridge/          # line reader, timestamping, bundle cache, supervise + restart
│   ├── lem-registry/        # the tool registry: one table → CLI help, tools.json, MCP tools/list
│   ├── lem-store/           # git + artifact access, shared by CLI and `lem mcp` so M0 cannot drift by design
│   └── lem-proto/           # shared wire types (bundle, status frames, tool records) — zero logic (§19)
├── store/                   # `git init` here; ignored by the source repo (note below)
│   ├── interface/
│   │   └── tools.json       # committed rendering of the registry (§5, §12.5)
│   ├── definitions/strata/
│   │   ├── definition.toml
│   │   └── extract.toml
│   └── bridges/
│       ├── qwen4-eval-a/
│       │   ├── desired.toml
│       │   └── history/
│       │       ├── index.jsonl
│       │       └── runs/<run-id>/meta.json
│       └── qwen4-eval-b/    # same definition, same model — the duplicate case is a fixture, not an afterthought
│           ├── desired.toml
│           └── history/…
├── artifacts/               # content-addressed; git references it by sha256 only (§5.3, §15)
│   └── <sha256[0:2]>/<sha256>.jsonl.gz
├── bridge-state/            # the bridge's own persistence (§4.4)
│   └── bridges/<name>/
│       ├── bundle.json
│       ├── bundle.prev.json
│       ├── rendered.argv.json   # references, never secret values (§4.4)
│       └── wal/<run-id>.jsonl
└── fixtures/
    ├── strata-mixed.log     # lines with and without timestamps
    ├── no-timestamps.log    # an engine that writes none at all
    ├── cr-progress.log      # 400 `\r` updates on one line → one seq, many update events
    └── silent-60s.sh        # a 60 s pause → gap marker
```

Four notes the tree itself cannot say:

- **`store/`, `artifacts/` and `bridge-state/` are git-ignored by the source repo.** A nested git repository
  inside the tree is a trap that springs on the first `git add -A`, and the run history would end up as a
  submodule-shaped accident.
- **`lem mcp` is a subcommand, not a fourth binary** (§15). In M0 there is no HTTP server yet: the CLI and the
  MCP shim both call `lem-store`, which is what makes "the two descriptions cannot differ" a property of the
  code rather than a promise of the test.
- **Two bridge directories, not one.** `qwen4-eval-a` and `qwen4-eval-b` are there because the duplicate-instance
  requirement (15) is the cheapest thing in this plan to break and the most expensive to notice later: same
  definition, same model, and neither the store path, the index, the WAL nor the status may collide.
- **No `lem-http` and no `lem-arbiter` here yet, and that is the point.** M0 has no transport and one host, so the
  registry and store must already be reachable without HTTP — requirement 18 verified by the shape of the spike,
  not by a review comment. Both crates join the workspace at M4 and M10 (§13).
- **These crate names are final.** `m0-spike/crates/` used the §19 workspace names, so the M1 lift
  was a `git mv`, not a rewrite — the spike tree is gone (`ba5cffe`); its code became the seed of the real crates.

## 19. Appendix — Repo & binary layout

Decided 2026-12-29 (owner), closing the gap the review found between §4.6 (crate layering) and the
repo. §4.6 stays the law (dependency direction, bans); this is the map — its human-readable guide is
[docs/REPO-STRUCTURE.md](../docs/REPO-STRUCTURE.md). One repo, one Cargo
workspace (§15), five binaries, runtime data never in the repo.

### 19.1 Repository tree

```
LLM-Engine-Manager/
├── Cargo.toml               # workspace: members = ["crates/*"]; musl is the release target (§15)
├── deny.toml                # single root file with per-crate scoping (§4.6 bans, §7 no-backtracking)
├── .cargo/config.toml       # musl linker flags
├── rust-toolchain.toml
├── crates/                  # the §4.6 layering; lib/binary roles in 19.2
├── ui/                      # SPA sources (§8); build output embedded into lem-server —
│                            #   no separate web server exists, anywhere, ever (§4.1)
├── definitions/             # the production definitions of §4.3 (strata, llama.cpp, vLLM, exec — M5);
│                            #   doubles as the only legal source of engine-specific test fixtures (§11)
├── bench/                   # declarative benchmark suites (§12.4)
├── tests/                   # cross-crate integration tests, run against real binaries
│   ├── harness/             #   the dev-only loopback server of §15 *M2–M3 test transport* —
│   │                        #   deleted when lem-http lands at M4 (review A1)
│   └── fixtures/            #   §18's log fixtures (strata-mixed.log, cr-progress.log, …)
├── docs/                    # this folder; REPO-STRUCTURE.md (guide to this map), user docs
│                            #   grow from M13, UNSUPPORTED.md (§11) lands there too
├── .github/workflows/       # the §14 checklist as CI gates (greps, deny, size, byte-identity, timers)
├── PLAN/                    # the spec: PLAN.md, 13 phase files, reviews
├── LICENSE
└── README.md
```

### 19.2 Crates → binaries

| `[[bin]]` | Crate | What it is | Joins |
| --- | --- | --- | --- |
| `lem` | `crates/lem` | CLI, `lem mcp` stdio (§15: in-process core entry), `lem up` (§4.9 — Q18's in-process-vs-socket choice does not change the layout) | M0 |
| `lem-bridge` | `crates/lem-bridge` | the per-engine bridge; shares only `lem-proto` with the server (§4.2) | M0 |
| `lem-server` | `crates/lem-server` | composition root: `main()` wiring `lem-http` + `lem-core` + stores. **Logic in here is forbidden**; it is the one allowed importer of `lem-http` | M4 |
| `lem-node` | `crates/lem-node` | node agent binary: hosts the `lem-arbiter` *library* (§4.7), supervises bridge children, speaks the §4.8 registration; one binary, different roles per §4.9 | M10 |
| `lem-operator` | `crates/lem-operator` | renders cluster objects from the git store (§4.8); the **only** component that ever reads or writes a kube API — §4.9's "nothing in §5–§12 reads kube" stays provable by crate boundary | M12 |

Libraries: `lem-core`, `lem-store`, `lem-registry`, `lem-proto` (wire types, zero logic),
`lem-allocator` (M7), `lem-arbiter` (M10, lib-only), `lem-http` (M4, web-facing leaf).

### 19.3 Spike → workspace transition

Done (`ba5cffe`): the M0 spike lived in this repo at `m0-spike/` (§18). Its crate names were
already the workspace names, so the M1 half of [Phase 1](PLAN-01-spike-and-config-store.md) lifted
them with `git mv m0-spike/crates/* crates/`, moved the fixtures to `tests/fixtures/`, and the last
P1 commit deleted `m0-spike/`. §18’s “not scaffolding” refers to the tree, not the code.

### 19.4 What never enters the repo

Runtime paths stay runtime: the git store (§5), `artifacts/` (§5.3), `bridge-state/` (§4.4), redb
files (§4.1), `ui/dist`, `target/`. The §18 git-ignore note generalises to the whole workspace — a
nested store repo inside the tree stays a trap, now explicitly ignored. `.progress/` follows the
same rule from day one: only `.gitkeep` is tracked; its contents and the coordination discipline
around them are specified in `AGENTS.md`.
