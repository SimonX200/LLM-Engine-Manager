# PLAN-REVIEW — 2026-12-29

← Master plan: [PLAN.md](PLAN.md) · [§13.1 phase index](PLAN.md#131-phase-plan)

**Reviewed:** [PLAN.md](PLAN.md) (all 23 requirements, §1–§18) and the 13 phase files
`PLAN-01…PLAN-13` at commit `ccd8f2e` (branch `impl/stage-1`).
**Method:** mechanical consistency checks (links, anchors, coverage, ordering — commands and results in
§1) plus a content review of the design itself and of every phase's scope/acceptance/exit criteria.

## 0. Verdict

**Sound enough to start P1; two spec contradictions must be resolved before P2/P3 begin, and one
structural decision (release-train cut line) deserves an explicit yes/no.** Requirement coverage is
complete (23/23), every open question has a home phase (20/20), and the phase web is internally
consistent. The load-bearing risks are not in the phase split — they are two places where PLAN.md
contradicts itself, and the sheer mass of v1.

---

## 1. Mechanical checks (all green unless noted)

| Check | Result |
| --- | --- |
| Relative file links in `PLAN/*.md` + `README.md` | 0 broken (script verified post-move) |
| Cross-file anchors (`#131-phase-plan`, `#13-milestones`, `#16-open-questions`, `#17-first-concrete-step`, `#18-appendix--m0-spike-layout`, `#1-goal`) | all 6 targets exist as headings |
| Order chain previous→next P1…P13 | complete, P1 root / P13 terminal |
| `Depends on` / `Required by` edges: phase files ↔ §13.1 table | symmetric (incl. the P1→P8 registry-seed edge and P7→P12 soft edge) |
| Acceptance mirrored from §13 in every phase file | 13/13 reference their §13 row; quotes match |
| “Real engine, no mock” demo rule present per phase | 13/13 |
| Requirements 1–23 → phase coverage | 23/23 (§3 below) |
| Open questions Q1–Q20 → decision phase assigned | 20/20 (§4 below) |
| Crate-join claims (`lem-http`→P4, `lem-arbiter`→P10) | §18, P4, P10 agree |

---

## 2. Findings

### A — Contradictions in the spec (fix in PLAN.md before the owning phase starts)

**A1 · The M2 transport paradox — a server is needed before the HTTP phase exists. (owner: P2, P4; spec: §4.2/§4.6/§13/§18)**
§13-M2 acceptance is “**Server offline 5 min** … replays on reconnect” — that needs a live,
authenticated server that can *be offline*. But §18 defers `lem-http` to M4, §4.6 puts *all*
WebSocket framing in `lem-http`, and §4.2 mandates “HTTPS + WebSocket, outbound only”.
[PLAN-02](PLAN-02-bridge-v1.md) says “server-side counterpart reaches `lem-core` through the trait —
still no `lem-http`”, which leaves the wire between P2 and P4 undefined.
**Fix:** add one locked row to §15 (or a §4.6 note): M2–M3 test the reconnect contract against a
**dev-only loopback harness** (plain authenticated socket, JSONL framing, never shipped, replaced by
`lem-http` in M4); the harness must not grow TLS or WS framing, or M4 has quietly moved earlier.
Mirror the one-liner into [PLAN-02](PLAN-02-bridge-v1.md) and [PLAN-04](PLAN-04-http-api-and-gui.md).

**A2 · The bridge/server extraction split is undeclared — and `regex-lite` may not support the half assigned to the bridge. (owner: P3; spec: §4.2/§7/§15)**
§7: “One spec, **evaluated by the bridge (cheap subset**, per line, in rule order) and re-evaluated by
the server on re-parse” — but *which blocks are the cheap subset* is never written down. The rest of
the plan assumes bridge-side captures (§13-M7 needs the `model_loaded` **seconds**, §4.2 says the
bridge “applies the extraction spec”, [PLAN-02](PLAN-02-bridge-v1.md) lists it,
[PLAN-03](PLAN-03-log-extraction.md) must split without a rulebook). §15 pins **`regex-lite`** in the
bridge, and regex-lite’s documented API is the *find* subset — capture-group extraction, which
`[field]/[metric]/[event]` depend on, has to be verified against the pinned version.
**Fix:** open P3 with a half-day spike that (a) produces the explicit rule-block table
(bridge: timestamp detect, level, error, noise/redact; server: fields/metrics/events/`observed_as` —
or whatever the spike proves) and folds it into §7, and (b) verifies capture support or replaces
`regex-lite` with `regex` and re-measures the §4.2 `< 15 MB` budget. Today the two constraints can
both be true only by accident.

### B — Gaps and structural risks (fix in the phase files / decisions)

**B1 · v1 mass — no early shipping point.** P1–P13 is one train; the first *operator-usable* milestone
with real breadth is M5, the first fleet capability is M10. The DAG already supports a cut:
**train 1 = P1–P9 (single host, agents, tuning — genuinely usable), train 2 = P10–P13 (fleet).**
Decision needed; if yes, each train gets its own demo + docs pass and P13 splits accordingly.

**B2 · Nobody owns updating the manager itself. (owner: P12)** The rollout story covers engine binaries
(run-tree copy) and cluster objects, but upgrading `lem-bridge`/`lem-node`/arbiter — the one static
binary the whole design leans on — has no phase, no policy (who pushes, version skew vs server,
rollback). `hello{agent_version, build sha256}` already reports what’s needed; add the *update* scope
to [PLAN-12](PLAN-12-deployment-targets.md).

**B3 · M7–M9 reservation gap.** From P7 the server holds a VRAM/core ledger with reservations, but
persistence semantics (TTL, epoch, rebuild-from-processes) arrive only in P10. A server crash during
P8/P9 can double-book on restart — the exact failure §4.7 exists to prevent. Either state explicitly
that P7–P9 reservations are best-effort single-host (acceptable for dev engines), or persist the
ledger in redb already in P7. **Recommend the latter** — it is a few days in the right crate
(`lem-allocator`) and removes a known trap; add “server restart → no double-booking, bridges
undisturbed” to the [P4](PLAN-04-http-api-and-gui.md)/[P7](PLAN-07-allocator-gpu-cpu.md) exit checklists.
*(Owner 2026-12-29: option **C** chosen instead — reconstruct from live bridge reports, no new
persistence; same drills, §15 *Ledger continuity (v0)*.)*

**B4 · API is unauthenticated from P4 until P8.** §2 declares one trust domain, so this is a *choice*,
not an oversight — but it’s implicit. Make it explicit in P4: bind to loopback/configured CIDR, log
the interim state, and don’t let P4 expose any write path that later needs a token retrofitted.

**B5 · P13 is overloaded.** Hardening + retention + full audit + docs + *closing all 20 open
questions* is too much for one phase, and Q11/Q15 (artifact/series durability) decide storage shapes
that P11 builds on. Move Q15 to be **decided** in P11 and Q11 there too (P11 already owns the
artifact store extension); P13 should verify decisions, not make them. ([PLAN-11](PLAN-11-resource-telemetry.md)
currently defers them to P13; [PLAN-13](PLAN-13-hardening-and-docs.md) repeats that — both need the same edit.)

**B6 · §13-M3 acceptance says “authored, **previewed**, committed” — the preview pane is a P4 GUI
thing.** [PLAN-03](PLAN-03-log-extraction.md) correctly ships a CLI preview; add half a sentence to
§13 M3 (“preview = CLI `extract preview` in M3, GUI pane in M4”) so the acceptance is testable when M3 closes.

### C — Nits (cheap, fix opportunistically)

| # | Nit | Where |
| --- | --- | --- |
| C1 | `interface/tools.json`: §5/§12.5 put the rendering *in the store*, §18 draws it at the spike repo root. Use `store/interface/tools.json` in the spike too. | §18 vs §5 |
| C2 | Post-M4 `lem mcp` stdio: calls core in-process or wraps HTTP? §12 says “facade over the HTTP API”, §18 M0 calls `lem-store` directly. Lock one rule in §15 (suggested: stdio = local shortcut to the same core trait; remote = HTTP facade). | §12.1/§18 |
| C3 | The ≤30-min timer exists twice (M12 no-runtime machine, M13 one script). Keep both, run the same timed CI drill once and cite it in both. | §13 |
| C4 | Clock-skew assumption unstated (cross-host `ingest_ts` in P10+). One line in §6: NTP expected; `seq` remains the ordering authority. | §6 |
| C5 | Perf budget exists for the bridge (5 MB/s) but not for the server ingest/index path. Add an end-to-end gate (P4 or P13). | §4.2 |
| C6 | §13 milestone table rows don’t carry per-row phase links (only the §13.1 intro + table). Fine — but if the table is ever edited, re-check §13.1. | §13 |

---

## 3. Requirement coverage (1–23 → phases)

| Req | Content | Phase(s) | | Req | Content | Phase(s) |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | any engine | P5 (+P1) | | 13 | bounded auditable auto-tune | P9 |
| 2 | GUI-editable, git-versioned | P4 + P1 | | 14 | MCP optional, one place | P8 |
| 3 | logs attributable to config | P1 (+P3) | | 15 | custom bridge name | P1, all |
| 4 | browsable history | P6 | | 16 | free VRAM, shared GPUs | P7 |
| 5 | direct URLs | P4 | | 17 | CPU cores + SMT | P7 |
| 6 | GPU mgmt + load/unload | P7 | | 18 | HTTP layer own module | P1 shape, P4 crate |
| 7 | server + light bridge | P1/P4 + P2 | | 19 | multi-host arbiter | P10 |
| 8 | all logs timestamped | P1 → P2 | | 20 | measured telemetry | P11 |
| 9 | bridge receives + persists config | P2 | | 21 | central k3s setup | P12 |
| 10 | no code per engine | P5 (+CI P13) | | 22 | without k3s | P12 |
| 11 | extraction is config | P3 | | 23 | request-scope params | P3 + P5 + P8/P9 |

## 4. Open-question board (decision home → revisit)

| Q | Decide in | Revisit | | Q | Decide in | Revisit |
| --- | --- | --- | --- | --- | --- | --- |
| Q1 grammar size | P3 | — | | Q11 artifact durability | **P11 (should, per B5)** | P13 |
| Q2 def. governance | P1 | P4 UI | | Q12 arbiter packaging | P10 | P12 |
| Q3 hot reload | P2 | P5 | | Q13 model distribution | P7 | P10 |
| Q4 model files | P5 | P13 | | Q14 counter contention | P11 | — |
| Q5 naming | **P1, now** | — | | Q15 series retention | **P11 (should, per B5)** | — |
| Q6 tuner reach | P9 | — | | Q16 CRDs anyway | P12 | — |
| Q7 tool folder | P8 | — | | Q17 detached engines | P12 | — |
| Q8 colocation cap | P7 | — | | Q18 `lem up` wiring | P12 | — |
| Q9 rename policy | P6 | — | | Q19 stdin_protocol | P8 | P1/P5/P9 posture |
| Q10 CPU oversubscr. | P7 | — | | Q20 probe traffic | P8 | P9 |

---

## 5. What is genuinely strong (keep, don’t erode)

- **Falsifiable first step.** §17’s gate (“if step 6’s output is pleasant to read…”) and the
  `qwen4-eval-a/b` duplicate fixture from day one mean the two cheapest-to-break claims break loudly.
- **Invariants as CI, not discipline.** Engine-name grep, framework ban, byte-identical renderings,
  one-device-reader, no-backtracking regex, size gates — §14 is a build matrix, and the phases inherit it.
- **Honesty sections.** §9.3’s “who may read which counter”, §4.8’s one honest cost with a forced
  choice, §11’s UNSUPPORTED.md exit, the measured noise floor and the “derived vs measured” grant
  label — the plan repeatedly prices its own trade-offs instead of hiding them.
- **Attribution as the spine.** `run_id ↔ config_rev ↔ definition_rev ↔ observed_runtime_params`
  makes every later feature (re-parse, tune comparability, drift) a query instead of an archaeology project.
- **Phase mechanics.** Acceptance mirrors §13 verbatim, exit checklists are scripts (chaos drills,
  byte-diffs, timers), and the double-linked DAG matches the per-file edges exactly (§1 above).

## 6. Recommended action sequence

*Status 2026-12-29 (implemented in the commit following this review):* items **1, 2, 3 (docs part),
6 (B4 part), 7 done** — §15 gained the *M2–M3 test transport* and *MCP stdio path* rows, §13 M3/M13
rows clarified, §6 clock discipline, §18 tools.json moved into the store, PLAN-02/04 harness wording,
PLAN-03 opens with the A2 split spike, PLAN-04 got B4/C5 items, PLAN-11 now *decides* Q11/Q15,
PLAN-12 owns manager self-update, PLAN-13 verifies instead of deferring.
**Decided 2026-12-29 (owner), implemented same day:** item 4 → `lem` stays as the name (§16 Q5,
PLAN.md status line); item 5 → two release trains, **v0 = P1–P9 / v1 = P10–P13** (§13 intro, §13.1,
P9 close-out item, P13 header); item 6 (B3) → **option C** — reservations reconstructed from live
bridge reports, locked as §15 *Ledger continuity (v0)* + §9.1 rule + P4/P7 drills + P10 promotion
note. The review is now fully dispositioned.
*Addendum:* the “source layout is not defined” gap raised after the review was closed the same day —
**§19 Repo & binary layout** (tree, crate↔binary table, spike→workspace transition, never-in-repo list).

1. **Now (docs-only, one commit):** resolve A1 (dev-harness row), B6 (§13-M3 wording), C1/C3/C4 nits;
   apply B5 edits to [PLAN-11](PLAN-11-resource-telemetry.md)/[PLAN-13](PLAN-13-hardening-and-docs.md).
2. **Before P2 starts:** A1 folded into [PLAN-02](PLAN-02-bridge-v1.md)/[PLAN-04](PLAN-04-http-api-and-gui.md) scope.
3. **Before P3 starts:** run A2 spike; write the split table into §7 and the outcome into §15.
4. **During P1 (Q5):** pick the real CLI name — cheapest moment it will ever have.
5. **Decision from the owner:** B1 release-train cut (P1–P9 / P10–P13) — yes changes §13 intro and P13 scope only.
6. **During P4/P7:** B3 ledger-persistence call + restart drills; B4 bind-address note. ✅ (B3=C, B4 done)
7. **During P12:** B2 manager-update scope.

*This file is a review, not a spec: where it contradicts [PLAN.md](PLAN.md), PLAN.md wins until an
action above is folded in.*
