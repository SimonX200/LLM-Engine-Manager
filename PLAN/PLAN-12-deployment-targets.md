# PLAN-12 · Deployment targets: k3s, systemd, single box (M12)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P12** of [P1…P13](PLAN.md#131-phase-plan) |
| Milestone | M12 — [§13](PLAN.md#13-milestones) |
| Spec | [PLAN.md](PLAN.md) §4.8, §4.9, §4.7 (authoritative — wins over this file) |
| Order | previous → [PLAN-11 · Resource telemetry](PLAN-11-resource-telemetry.md) · next → [PLAN-13 · Hardening & docs](PLAN-13-hardening-and-docs.md) |
| Depends on | [P10](PLAN-10-multi-host-arbiter.md) (the node agent — arbiter + bridge children — and its `hello`/`assign` protocol already work), [P2](PLAN-02-bridge-v1.md) (the bundle is the thing that starts identically everywhere), [P4](PLAN-04-http-api-and-gui.md), [P11](PLAN-11-resource-telemetry.md) (telemetry must hold on all three shapes) |
| Required by | [P13](PLAN-13-hardening-and-docs.md) (the ≤30-min one-script install *is* an M13 acceptance item) |

## Goal

Requirements 21 + 22: **k3s learns about the fleet once and never hears about an individual engine
again** (adding an engine is one commit, zero new k8s objects), and the *same* registration protocol
runs on systemd-only hosts and in a single-process `lem up` with no container runtime at all.

## Scope

**k3s (§4.8):**

- Three cluster objects, touched once: `lem-server` Deployment, `lem-operator` (renders cluster
  objects from the git store; **no CRDs** — git is the API; `crates/lem-operator` joins here, §19.2),
  `lem-node` DaemonSet (arbiter + one supervised bridge child per placed engine; the `lem-node`
  binary exists since [P10](PLAN-10-multi-host-arbiter.md) and is completed for real deployment here, §19.2).
- Registration flow completed (§4.8): first-time host lands `pending` until labelled; idempotent
  `hello`/`assign`; `unassigned` / `missing_bridge` states live in the UI.
- **Enrolment & identity:** `lem host enroll --name l40-1` prints the one command/values block; agent
  generates ed25519 locally, server issues short-lived cert bound to `host_id`, renewed on reconnect;
  reimaged node = new identity (old reservations expire via TTL, grants signed elsewhere rejected);
  revocation + alert on revoked identity presenting.
- **The four "no"s enforced (§4.8):** no per-bridge YAML, no ConfigMap/Secret for engine config, no
  kubeconfig in bridges/arbiters, no container image per engine build (run-tree rollouts,
  `lem engine roll`).
- **Drain-on-restart default (§4.8):** agent refuses to exit until every bridge reported `stopped`
  or hit drain timeout; detached engines opt-in via `agent.detach_engines = true` only.

**systemd + single box (§4.9):**

- `lem-server.service`, `lem-node.service` (same binary, role flag) on bare metal/VMs.
- `supervision = bridge | systemd | k8s` declared per node and **enforced at registration** — server
  refuses unsupervised/doubly-supervised combinations (§4.9, §14). `systemd` mode: agent starts
  transient scopes (`systemd-run --unit lem-<bridge>…`), bridge **adopts** via `pid_match`;
  `CPUAffinity=`/`MemoryMax=`/`OOMPolicy=` become systemd's job.
- `lem up`: server + node agent + arbiter in one process — the §4.6 trait, no HTTP, no TLS, no inbound
  port; same git store, ledger, grants.
- **Mixed fleet is the normal case:** a k3s node and a systemd-only host in one fleet, one allocator,
  one GUI — nothing in §5–§12 reading a kube API (§4.9).

**Manager self-update (review B2):**

- Upgrading `lem-node` / `lem-bridge` / arbiter binaries is a managed rollout, not an SSH habit: the
  server serves versioned manager artifacts (the `hello{agent_version, build sha256}` of §4.8 is
  already the reporting channel), a per-host update is a **plan step** with rollback = re-pin the
  previous hash (§14: no mutating action without a printed rollback).
- Declared version-skew rule (e.g. agent within N minor versions of the server); an agent outside it
  registers as `agent_outdated` — refused work, visible state, not silent misbehavior.
- k3s: the DaemonSet's image tag is the artifact reference; systemd hosts: the agent swaps its binary
  at a quiesced point, honoring the §4.8 drain rules.

## Not in this phase

- Secret-handling audit, retention, final install-script hardening → [P13](PLAN-13-hardening-and-docs.md)
  (here: the shapes exist and the timer starts; there: it's proven ≤ 30 min from a fresh machine).
- `docs/UNSUPPORTED.md` final pass and user docs → [P13](PLAN-13-hardening-and-docs.md).

## Acceptance (§13 row M12)

The same bundle starts the same engine on a k3s node and on a systemd-only host; adding a 5th engine
is one commit and zero new k8s objects; a machine with no container runtime reaches a working manager
in ≤ 30 min; `supervision` is declared, and a doubly-supervised or unsupervised engine is refused at
registration. Demo against a **real** fleet (§13 note).

## Exit checklist

1. `kubectl get all -n <ns>` unchanged before/after adding the 5th engine — the "zero objects" claim as a diff.
2. A `lem-node` rollout on k3s: engines stop cleanly (drain), come back, hold their grants (epoch bump accounted for, [P10](PLAN-10-multi-host-arbiter.md) fencing).
3. Same bridge definition + config applied to the k3s node and the systemd host → byte-identical rendered argv (§4.4 hash check).
4. Timer run: fresh VM, no container runtime → working manager (`lem up`) ≤ 30 min.
5. Re-enrol a reimaged node under the old DNS name: treated as a new identity; old host's reservations expire visibly.
6. An attempt to run the same engine supervised twice is refused at registration with the mode named.
7. Manager-self-update drill on one host per shape: bridges land on the new binary, engines
   undisturbed, and rollback re-pins the previous hash (review B2).

## Open questions this phase should settle ([§16](PLAN.md#16-open-questions))

- **Q12** arbiter packaging — DaemonSet vs systemd unit vs both (this phase answers "both", decide co-location with first bridge pod).
- **Q16** CRDs anyway? — only this phase can show whether a `Bridge` CRD would actually beat a commit.
- **Q17** detached engines: `systemd-run --scope` vs double-fork, and who reaps orphans.
- **Q18** `lem up`: in-process trait vs loopback socket (§4.9 already argues trait; confirm).

## What later phases take from here

| Artifact | Consumed by |
| --- | --- |
| Enrolment/cert chain, revoke path | [P13](PLAN-13-hardening-and-docs.md) (auth hardening covers human + agent + host identities together) |
| The three deploy shapes + install scripts | [P13](PLAN-13-hardening-and-docs.md) ("fresh machine → one script") |
| `docs/UNSUPPORTED.md` fleet coverage | [P13](PLAN-13-hardening-and-docs.md) |
