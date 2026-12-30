# AGENTS.md — working rules for this repository

For AI agents and humans contributing to LLM Engine Manager (`lem`). This file governs **how to
work here**; [PLAN/PLAN.md](PLAN/PLAN.md) governs **what to build** — on any conflict, the PLAN wins.

> Naming trap to avoid: this is the **dev repo's** AGENTS.md. The agent-facing `AGENTS.md` that
> `lem` itself installs for its users' agents is *generated* from the tool registry
> ([PLAN/PLAN.md §12.5](PLAN/PLAN.md#125-one-place-mcp-optional-requirement-14) →
> `<install>/share/lem/AGENTS.md`). Never hand-edit or mix the two concepts.

## Orient fast

| Need | Go to |
| --- | --- |
| Requirements, architecture, decisions | [PLAN/PLAN.md](PLAN/PLAN.md) (spec) — §15 locked decisions, §16 open questions |
| What is built when + acceptance per step | [§13.1 phase index](PLAN/PLAN.md#131-phase-plan) → `PLAN/PLAN-0N-*.md` |
| Where files live | [PLAN/PLAN.md §19](PLAN/PLAN.md#19-appendix--repo--binary-layout) (norm) + [docs/REPO-STRUCTURE.md](docs/REPO-STRUCTURE.md) (guide) |
| Latest review + dispositions | `PLAN/PLAN-REVIEW-*.md` |
| **What is in flight right now** | `.progress/` — see protocol below |

## Hard rules (CI enforces most; §14 of the PLAN is the full list)

- **Engine names never appear in `crates/`** (§11). Engine-specific **definition** fixtures
  (definitions + extraction specs) live in `definitions/` — the only legal source of those;
  captured **log** fixtures for tests live in `tests/fixtures/` (§19.1).
- `lem-http` is a web leaf: handlers decode → one `lem-core` call → encode; `axum`/`hyper`/`tower`
  are banned everywhere else (§4.6). `lem-server`/`lem-node` are composition roots — `main()` only.
- `lem-bridge` depends on nothing shared with the server except `lem-proto` (wire types, zero logic).
- Only the server writes git; bridges/arbiters never do (§4.7).
- No backtracking regex engines, period; extraction rules carry compiled-size limits (§7, §15).
- **User-editable config files** (`desired.toml`, `definition.toml`, `extract.toml`, env-file
  secrets): readers strip **one leading UTF-8 BOM** (`lem_proto::strip_utf8_bom`); git always
  keeps the user's raw bytes, and tool/model inputs are never stripped. env-file parsing rejects
  NUL bytes and pins grammar per line (see `secrets.rs` tests).
- Docs in this repo are English. Commit style follows `git log` (`docs(plan):`, later
  `feat(P<N>):` per phase). A change to PLAN prose that alters a decision cites §15 with a reason —
  decision changes are plan changes, not drive-by edits.
- Every phase PR links its acceptance: “closes PLAN-0N exit 2,3” / “§13-M<N> demo: …”.
- **Nothing invented may appear in any protocol file** (`.progress/`, reports, journals):
  timestamps only from `date -u` taken *inside the same command* that writes them — never
  model arithmetic; counts, hashes, measurements only from real command output of *this* run.
  If a value cannot be observed at write time, omit the field or write `-` — an estimated
  number in a log is worse than a gap, because the whole point of the journal is that it can
  be trusted when memory cannot. Known breach: R9 (fabricated timestamp increments, owner-caught).

## `.progress/` — continuous, local, disposable

`.progress/` is **gitignored except its `.gitkeep`** (see `.gitignore`). It exists so multiple
agents/PRs sharing a checkout can see who is doing what *right now* — without mutable state files
riding along in PRs and conflicting there.

**Ground truth stays ground truth: git history + the phase files' exit checklists.** `.progress` is
scratch. Any contradiction is resolved in favour of git. If it vanishes or lies, work must still be
resumable from `git log` + the current phase file alone — that is *why* it is ignored, and the
reason commit messages stay self-contained (phase + task named).

### Layout

```
.progress/
├── current.md   # one live claim: who is working on what, right now
├── log.md       # append-only journal, one Markdown table — the index
├── progress-<YYYY-MM-DD>-<topic>.md   # one file per work topic — the story (see below)
└── notes/       # optional per-task scratch (ignored, free-form)
```

### `current.md` — the claim board

- **Start of work:** write your claim, replacing the file:
  `agent: <name or branch> | phase: P<N> (<M milestone>) | task: <PLAN-0N exit-checklist # / §-ref> | since: <UTC RFC 3339>`
- One claim per file — that is the whole point. If a foreign claim is fresh (< 2 h), take another
  task or coordinate first; never silently overwrite it.
- **End of work:** set the file to `idle` (one line). Leave no stale claim behind — stale claims
  mislead the next agent worse than no claim.

### `log.md` — the journal (one Markdown table)

The journal is a **single Markdown table**: one fixed header block, one row per meaningful boundary,
append at the bottom. Create the header once, on first use:

```markdown
| time (UTC) | phase | agent | step | commit | topic |
| --- | --- | --- | --- | --- | --- |
| 2026-12-29T15:04Z | P1/M0#4 | pi-main | done: bundle persisted, kill-server drill passed | 1a2b3c4 | progress-2026-12-29-plan-phases.md |
```

- Append **one row at meaningful boundaries** — exit-checklist item done, tests green, commit
  landed, blocker hit — never per tool call.
- Refer by: phase file + exit-checklist number (or §17 step number), commit hash, file path.
  `commit` and `topic` are `-` when not applicable; keep the `step` cell short — detail belongs in
  the commit message or the topic file, not here.
- **No pipes inside cells** (escape would break the table) — use commas; keep the row parseable.
- **Never** log secrets, tokens, engine output, or diffs — this file is a shared room, not a dump.
- Append-only: append at the bottom; never rewrite, never re-sort, never delete rows — corrections
  are new rows.
- If a topic file (below) covers the work, name it in the `topic` column.

### `progress-<YYYY-MM-DD>-<topic>.md` — topic files

`log.md` answers *what happened, in order, across everything*; a topic file answers *how one topic
unfolded* and keeps that followable **after the fact** — which is why they are dated and never
rewritten. One coherent topic (a phase slice, a refactor, an investigation, a decision thread) =
one file.

- **Create at topic start** as `progress-<UTC-date-of-first-entry>-<kebab-topic>.md`, e.g.
  `progress-2026-12-29-plan-phases-and-repo-scaffold.md`. The date never changes; closing is marked
  in the header, not by renaming.
- **Header at creation:**
  `agent: <name or branch> | phase: P<N> (<M milestone>) | task: <PLAN-0N exit-checklist # / §-ref>`
  `status: active   started: <UTC RFC 3339>   ended: -`  *(status: active | done | partial | blocked)*
- **Body: append `HH:MM UTC` entries as work happens** — the detail that does not fit a journal
  line: reasoning, dead ends, measurements, decision records, command results worth keeping.
  Never rewrite an entry; corrections get their own timestamp.
- **End with an Outcome block:** what landed (commits/range), what did not, follow-ups (as
  exit-checklist refs or §16 Q numbers); then set `status:` and `ended:`.
- **Relation to `log.md`:** the journal stays the cross-topic index — its rows carry the topic file
  in the `topic` column. Grep `log.md` for the overview, open the topic file for the story.
- Topic files obey every `.progress` rule: local-only, no secrets or diffs, disposable — anything
  worth keeping forever belongs in commits, phase files, or PRs, never only here.

### Journal review — the protocol is a work product, review it like one

Every `.progress/` output is subject to adversarial review, because it is the memory multiple
agents act on:

- **When:** at every phase close, after every Rückläufer row, and whenever the journal drove a
  decision that later proved wrong — dispatch the `reviewer` (or `log-code-explorer` for cheap
  spot checks) over the journal and topic files.
- **What to check:** every timestamp against `git log`/file mtimes, every count and hash against
  the referenced artifact, every claimed test result against a re-run, every "done" against a
  diff. Journal claims are claims: same trust-but-verify standard as a subagent report.
- **On findings:** never rewrite history — append a correction entry with the real `date -u`
  time, add a Rückläufer row, and treat the *content* the bad entry misled as suspect
  (re-verify work done "on time" that was not).
- The journal reviewer's own verdict gets logged in `log.md` like any review.

### PR etiquette

- A PR never touches `.progress/` (it cannot — gitignored; if it ever appears in a diff, that is a
  bug: fix `.gitignore`, not the PR).
- Before opening a PR, append a `log.md` line referencing the branch and what it closes.
- When a phase's exit checklist is fully green: tick the phase — status line in its file header and
  the §13.1 row — and log one final line: `phase: P<N> closed`.
