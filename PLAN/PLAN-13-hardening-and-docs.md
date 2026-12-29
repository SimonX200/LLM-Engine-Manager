# PLAN-13 · Hardening, retention & docs (M13)

← Back to the master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

| | |
| --- | --- |
| Phase | **P13** of [P1…P13](PLAN.md#131-phase-plan) — final |
| Milestone | M13 — [§13](PLAN.md#13-milestones) |
| Release train | v1 (fleet) — v0 was closed at [P9](PLAN-09-auto-tune.md) |
| Spec | [PLAN.md](PLAN.md) §5.3, §4.4, §9.3 (volume/retention), §12 (agent auth), §11, §16 (authoritative — wins over this file) |
| Order | previous → [PLAN-12 · Deployment targets](PLAN-12-deployment-targets.md) · next → — (v1 complete) |
| Depends on | **all of [P1](PLAN-01-spike-and-config-store.md)–[P12](PLAN-12-deployment-targets.md)** — this phase hardens what they shipped; nothing here may need a `src/` change that one of them should have owned, so findings roll *back* into the owning phase's area |
| Required by | — (release gate) |

## Goal

Make the system safe to run unattended: secrets, caps, retention, drift, auth — all the things earlier
phases wired but did not yet attack — and the promise that a stranger can stand the whole thing up:
**fresh machine → working manager in one script, ≤ 30 min** (§13 row M13). Also closes out
[§16](PLAN.md#16-open-questions): every open question either decided, or consciously deferred out of v1 in writing.

## Scope

- **Secret handling audit (§4.4):** plaintext never in git/API/log/`rendered.argv.json`; scrubbing
  proven by planted canaries end-to-end; `0400` secret dir + containment checked; rotation path documented.
- **Log/telemetry hygiene (§6, §9.3):** line caps, `max_log_bytes` + rotation, gap markers verified
  under real load; WAL bounded.
- **Retention & artifact durability (§5.3):** `keep = true` = pinned (never GC'd), others collected
  after `retention_days`; mirroring to `artifact_mirrors` with hash verify on write and read;
  `artifact_missing` stays visible, never an empty log; **verify the Q11/Q15 decisions made in
  [P11](PLAN-11-resource-telemetry.md)** are implemented end-to-end (mirror roots, media, alert path,
  raw-series window) — this phase checks them, it does not make them (review B5).
- **Drift detection end-to-end (§4.4, §10, §9.2):** diverged bundle cache, inherited-cpuset drift,
  rendered-vs-sent argv — each a named visible state in GUI + API + `lem`, and each with the documented operator action.
- **Auth hardening (§12.1, §4.8):** human tokens + agent tokens (roles, budgets, expiry, revocation) +
  host certificates (short-lived, renewed, revoked ⇒ alert) audited together; `Lem-Actor` present on
  every mutation from every door; default-deny on writes for unauthenticated.
- **The `§14` checklist as CI:** every working agreement that can be a build rule is one — engine-name
  grep over `src/` (§11), no backtracking regex (`cargo-deny`), web frameworks banned outside
  `lem-http`, registry renderings byte-identical, one device reader, bridge size + idle-CPU gates (§4.2).
- **Docs:** install (all three shapes from [P12](PLAN-12-deployment-targets.md)), one worked
  "add an engine" walkthrough on the generic `exec` definition from
  [P5](PLAN-05-engine-definitions.md), the `AGENTS.md`/`TOOLS.md` surfaces verified against §12.5,
  `docs/UNSUPPORTED.md` final (§11), and an honest limitations page.
- **§16 sweep:** Q1–Q20 each get a decision record (lock into §15 with a reason, or document as
  post-v1) — the open-questions list may not survive v1 as a list.

## Not in this phase

- New capabilities. If hardening reveals one needed (a missing refusal state, an unclamped knob), the
  fix belongs to the owning phase's area — e.g. ledger → [P7](PLAN-07-allocator-gpu-cpu.md)/[P10](PLAN-10-multi-host-arbiter.md),
  extraction → [P3](PLAN-03-log-extraction.md) — not as a new phase.

## Acceptance (§13 row M13)

Fresh machine → working manager in one script, ≤ 30 min. Plus: the §14 CI rules all green, planted
secrets found nowhere, retention drill proven, revoked token rejected. Demo against a **real** engine
(§13 note).

## Exit checklist

1. Timed fresh-install run of the one script on each deploy shape (k3s host, systemd host, `lem up`) —
   the same CI drill M12's ≤30-min timer cites, run once (§13, review C3).
2. Chaos pass over the §4.7 failure matrix with the full stack live (server, arbiter, host, reconnect).
3. Retention drill: GC runs; a `keep = true` run survives, its mirror verified by hash; a deleted
   primary resolves from mirror; an unrecoverable one shows `artifact_missing`.
4. Audit log: every mutation in the drill window carries an actor (human or `mcp:<actor>`) and resolves
   to a commit (§12.1, §14).
5. §16 register closed: 20/20 questions decided or deferred in writing.
6. `PLAN.md` §15 updated with anything this phase locked; phase files marked ✅ with the demo date.

## What ships with v1

The complete requirement set 1–23 of [§1](PLAN.md#1-goal), the §13 milestone chain M0→M13 done, and
every phase file above pointing back here as the record of what was actually built.
