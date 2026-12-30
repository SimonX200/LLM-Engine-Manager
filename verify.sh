#!/usr/bin/env bash
# PLAN-01 acceptance script (M0 §17 + M1, §13 rows M0/M1). Everything under ./store,
# ./artifacts, ./bridge-state is runtime state and git-ignored by the source repo (§19.4).
# Run from the repo root. Real engine substitute: fixtures replay via /bin/cat — the line
# reader and the store contract are the real ones (full engine supervision: P2).
set -euo pipefail
pass=0
ok() { pass=$((pass+1)); echo "PASS $1"; }
die() { echo "FAIL $1"; exit 1; }
if ! cd "$(dirname "$0")"; then die "cd to repo root failed"; fi
WORK=""
if ! WORK=$(mktemp -d); then die "mktemp work dir failed"; fi
cleanup() {
  if [ -d store.hidden ] && [ ! -d store ]; then mv store.hidden store || true; fi
  rm -rf "$WORK" || true
}
trap cleanup EXIT
LEM="./target/debug/lem"

# Fail-closed no-match scan: rc 1 = no match (pass), rc 0 = match (die), rc>=2 = scan failure (die).
grep_no_match() {
  local label="$1" root="$2" pat="$3"
  shift 3
  local rc=0
  grep -rq "$@" -- "$pat" "$root" || rc=$?
  if [ "$rc" -eq 0 ]; then die "$label: matched '$pat' under $root"; fi
  if [ "$rc" -ne 1 ]; then die "$label: scan failed (grep rc=$rc) under $root"; fi
}

echo "== 0. build + unit tests =="
if ! cargo build -q 2>"$WORK/build.log"; then
  cat "$WORK/build.log" >&2 || true
  die "workspace build (cargo stderr above)"
fi
TEST_LOG="$WORK/cargo-test.log"
if ! CARGO_TERM_COLOR=never cargo test --workspace >"$TEST_LOG" 2>&1; then
  cat "$TEST_LOG" >&2 || true
  die "unit tests (cargo test --workspace exited non-zero)"
fi
if ! python3 - "$TEST_LOG" <<'EOF'
import re, sys
txt = open(sys.argv[1], encoding="utf-8", errors="replace").read()
rows = []
cur = None
for line in txt.splitlines():
    hm = re.match(r"^\s*(Running|Doc-tests)\s+(.*)$", line)
    if hm:
        if hm.group(1) == "Running":
            m = re.search(r"\(([^)]+)\)\s*$", line)
            if m:
                base = m.group(1).rsplit("/", 1)[-1]
                cur = re.sub(r"-[0-9a-f]{16}$", "", base)
            else:
                cur = line.strip()
        else:
            cur = line.strip()
        continue
    rm = re.match(r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored", line)
    if rm:
        rows.append((cur or "unknown", rm.group(1), int(rm.group(2)), int(rm.group(3)), int(rm.group(4))))
assert rows, "cargo test produced no 'test result:' lines"
bad = [r for r in rows if r[1] != "ok" or r[3] != 0]
assert not bad, f"failing test harnesses: {bad}"
# Per-harness exact expected pins covering all 25 cargo-test harness rows (21 test binaries +
# 4 Doc-tests rows). Update when adding tests deliberately; drift fails loudly naming the harness.
# (lem-bridge's bin is `test = false` — thin composition root, no unit-test harness row.)
# T4c move-only test extraction: lem-bridge's former single 84-test inline surface is now split
# into the lib unit-test row (only the internal-machinery tests kept in src/internal_tests/)
# plus five integration harnesses under crates/lem-bridge/tests/ (public-API tests); the same
# move applies to lem-proto/lem-registry/lem-store (their lib rows keep only the internal-machinery
# tests, the public-API tests moved to tests/); and the 2400-line lem/tests/cli.rs monolith is
# split by domain into cli_store/cli_bridge/cli_secrets/cli_meta (shared helpers in tests/common).
# Totals unchanged by that move; only the per-harness distribution moved.
# T4 hardening wave (supervisor regression proofs): session_run +2 (final-line race under a
# 50-line burst-exit engine; WAL-open failure kills+reaps instead of orphaning) and supervisor
# +3 passed (S9 WAL-orphan fatal-exit drill, S10 SIGKILL lock-release + stale engine.pid
# removal, CRASH_QUICK_S floor pin) +1 deliberate #[ignore] (crash-counter reset boundary —
# needs a >10 s wall-time survivor; see EXPECTED_IGNORED).
# T4 hardening wave 2 (gate-shape + mutation-gap closures): bundle_store +2 (apply_bundle
# refuses what persist_bundle accepts; wal-symlink component-guard scope pinned), supervisor
# +2 (S11 waiting_for_secret status-shape cross-check, S12 status/stop subcommand doors),
# validate +1 (policy ceiling/floor boundaries), render +1 (case-insensitive env-key guard),
# secrets +1 (K8s broken ..data symlink = error class, never missing), cli_meta +1 (BOM
# boundary shapes on the desired.toml read path).
# T4 review wave (verdict request-changes closures): supervisor +1 (a_daemon_inheriting_the_pipe
# — CRITICAL-1 bounded post-reap drain: one-shot grace bound + supervised TERM answer),
# supervisor +1 (s13 prepare-refusal terminal stopped status — W3), lem_bridge +1 (atomic_write
# 50-writer/reader churn drill — W2), supervisor +1 (s14 symlinked state-site refusal — W5),
# lem_bridge +3 (WAL line-fault W4 + WAL-symlink W5 + guard-after-lock W6 — internal),
# bundle_store +1 (apply.lock serialization drill — W6).
# P2/T5 (WAL durability + streaming-read foundation): NEW harness `wal` +8 (reader surface:
# torn-tail recovery x4, corrupt mid-file x4, seq rewind within/across parts, run_id mismatch,
# symlink refusal, traversal refusal, runs/latest listing + the §6 max_log_bytes rotation drill
# against the real one-shot session), supervisor +2 (kill9_mid_stream_leaves_no_phantom_records,
# concurrent_two_bridges_no_collision — PLAN-02 exit #5). Total 179 -> 198 (T5 coder +10, T5 tester +7, T5 review +2), rows 23 -> 24.
# P2/T6 (WAL replay driver): NEW harness `replay` +7 (dedup contract (run_id, seq, update_idx):
# exact-dup first-wins incl. retry-stamp observability, same-seq \r updates as distinct keys,
# same-key payload conflict hard error + truncation bound + cross-part, torn-tail/hole inheritance,
# cross-part/cross-run determinism + caller-slice order + byte-stability, refusal gates incl.
# symlink ELOOP-loud, REAL one-shot session CR-update replay == physical WAL), supervisor +1
# (replay_after_kill9_matches_live_stream — PLAN-02 exit #1 "replay by run id": post-SIGKILL
# replay == physical complete lines, dupes_dropped == 0, then planted exact-dup + torn tail ->
# dupes_dropped == 1, stream byte-identical). Total 198 -> 206 (replay harness +7, supervisor +1), rows 24 -> 25.
# T6 replay adversarial wave: replay harness +7 (200 MiB eager-drain pin + the NO-cap REVIEWER
# CANDIDATE for T8; DedupConflict preview bounds at multibyte/empty/control edges; cross-part
# conflict error shape — logical coords only, no part positions, both sides previewed;
# update_idx holes/non-monotonicity accepted, u32::MAX rides; replay_runs mid-file/conflict/
# open-time attribution at position 1 + iterator continuation + run-level-laziness kill-pin (NOT record-level — T8 prereq); live
# session mid-replay prefix semantics vs post-stop re-open; empty/torn-tail-only/blank-line
# degenerate part sets). Total 206 -> 213 (replay harness +7), rows unchanged at 25.
EXPECTED = {
    "lem": 3,           # bin unit tests crates/lem/src/main.rs
    "cli_store": 2,     # crates/lem/tests/cli_store.rs (T4c domain split: interface-commit + extract/unit-rev drills)
    "cli_bridge": 6,    # crates/lem/tests/cli_bridge.rs (T4c domain split: bridge set/online-run/slug/push-bundle/push-cap drills)
    "cli_secrets": 2,   # crates/lem/tests/cli_secrets.rs (T4c domain split: secret-mode/env_file + symlink-escape drills)
    "cli_meta": 10,     # crates/lem/tests/cli_meta.rs (T4c domain split: exit codes / typed records / rejected-metadata atomicity / BOM + T4 BOM-boundary read-path shapes)
    "mcp": 6,           # crates/lem/tests/mcp.rs
    "lem_bridge": 23,   # crates/lem-bridge src/internal_tests/ (7 spec + 1 session cap_line + 4 bundle_store fault/symlink + 7 secrets fd/grammar/scrub + 1 fsutil atomic-write churn W2 + 3 T4 review: WAL line-fault W4 / WAL-symlink W5 / guard-after-lock W6) — private-machinery unit tests only after T4c
    "bundle_store": 12, # crates/lem-bridge/tests/bundle_store.rs (public persistence surface: roundtrip/rotation/degraded/tamper/symlink/name-guard + T4 envelope pair & wal-symlink scope pin + T4 W6 apply.lock serialization drill)
    "render": 14,       # crates/lem-bridge/tests/render.rs (public §11 render/parse surface + grammar table + T4 case-insensitive env-key guard)
    "secrets": 15,      # crates/lem-bridge/tests/secrets.rs (public resolver surface: open/resolve/containment/mode/missing-refs + T4 K8s broken-..data symlink class)
    "session_run": 12,  # crates/lem-bridge/tests/session_run.rs (one-shot run_bridge: seq/gap/truncation/secret-scrub/env_file/persist + T4 final-line race & WAL-orphan proofs)
    "validate": 20,     # crates/lem-bridge/tests/validate.rs (public validate-before-apply surface + policy ceilings/dry-run/shape + T4 ceiling/floor boundaries)
    "supervisor": 22,   # crates/lem-bridge/tests/supervisor.rs (T4b drills S1-S8 + T4 hardening S9 WAL-orphan / S10 SIGKILL lock-release / S11 status-shape cross-check / S12 status-stop doors / crash-floor pin + T4 review a_daemon_inheriting_the_pipe_cannot_hang_the_drain / s13 prepare-refusal terminal status / s14 symlinked state-site refusal + P2/T5 kill9 mid-stream durability drill / concurrent two-bridge no-collision drill + P2/T6 replay_after_kill9_matches_live_stream; driven through the real lem-bridge binary + P2/T5 tester wave: kill9-during-rotation crash window, live-reader mid-read snapshot vs post-stop completeness, rotation-open failure fatal path)
    "replay": 14,       # crates/lem-bridge/tests/replay.rs (P2/T6 WAL replay driver: (run_id, seq, update_idx) dedup first-wins + retry-stamp observability, same-seq \r updates distinct keys, same-key payload conflict hard error + truncation, torn-tail/hole inheritance, cross-part/cross-run determinism + caller-slice order + byte-stability, refusal gates, real one-shot session CR-update replay == physical WAL + T6 adversarial wave: 200 MiB eager-drain/no-cap pin, preview multibyte/empty/control bounds, cross-part conflict shape, update_idx holes/non-monotonic, replay_runs attribution + laziness, live mid-replay prefix, degenerate part sets)
    "wal": 14,         # crates/lem-bridge/tests/wal.rs (P2/T5 WAL reader surface: torn-tail recovery, corrupt mid-file hard errors, seq rewind within/across parts, run_id mismatch, symlink refusal, traversal refusal, runs/latest listing + the max_log_bytes rotation drill vs the real session + P2/T5 tester wave: numeric part-order 13 parts, torn-tail position matrix (multibyte/escaped-quote/empty parts), listing hygiene (garbage/part-shape fakes/symlink ELOOP-loud), seq corners (same-seq updates, boundary holes, equal-at-boundary))
    "lem_proto": 1,     # crates/lem-proto src/internal_tests/civil.rs (civil_from_days roundtrip — private-machinery unit test only after T4c)
    "wire": 14,         # crates/lem-proto/tests/wire.rs (public wire surface: bundle/record/frame serde, sha pinning, enum wire names; carries the deliberate W1 #[ignore] probe — see EXPECTED_IGNORED)
    "lem_registry": 0,  # crates/lem-registry lib (all 9 tests moved to tests/registry.rs after T4c)
    "registry": 9,      # crates/lem-registry/tests/registry.rs (public tool surface: call/render_*/tools + byte-exact golden fixtures)
    "lem_store": 10,    # crates/lem-store src/internal_tests/store.rs (git-plumbing unit tests: git/git_bytes, staged_blob_exists, staged_definition_unit_rev)
    "store": 4,         # crates/lem-store/tests/store.rs (public store surface: init/commit/index/artifact)
    "Doc-tests lem_bridge": 0,
    "Doc-tests lem_proto": 0,
    "Doc-tests lem_registry": 0,
    "Doc-tests lem_store": 0,
}
# Deliberate ignored-test expectation (bumped from 0): the W1 lenient-foreign-payload probe
# lives in the lem-proto `wire` integration harness (moved there by T4c) with a documented
# #[ignore] reason (see crates/lem-proto/tests/wire.rs). T4 hardening adds one more: the
# supervisor crash-counter-reset boundary drill (a >CRASH_QUICK_S = 10 s wall-time survivor
# session is needed; classification is inline in supervise(), not factored out) with a
# documented repro. Every other harness must keep ignored == 0; drift fails loudly.
EXPECTED_IGNORED = {"wire": 1, "supervisor": 1}
seen = {}
for name, status, passed_h, failed_h, ignored_h in rows:
    assert name in EXPECTED, (
        f"unexpected cargo-test harness row {name!r} (update EXPECTED when adding tests deliberately)"
    )
    seen.setdefault(name, []).append((status, passed_h, failed_h, ignored_h))
for name in sorted(EXPECTED):
    assert name in seen, f"expected harness row {name!r} missing from cargo test output"
    entries = seen[name]
    assert len(entries) == 1, f"harness {name!r} produced multiple test-result rows: {entries}"
    status, passed_h, failed_h, ignored_h = entries[0]
    want_ignored = EXPECTED_IGNORED.get(name, 0)
    assert status == "ok" and failed_h == 0 and ignored_h == want_ignored, (
        f"harness {name!r} not clean: status={status} failed={failed_h} "
        f"ignored={ignored_h} expected_ignored={want_ignored}"
    )
    want = EXPECTED[name]
    assert passed_h == want, (
        f"harness {name!r}: expected exactly {want} passed tests, got {passed_h} "
        "(update EXPECTED when adding tests deliberately)"
    )
    print(f"  harness {name}: {passed_h} passed == expected {want}, {failed_h} failed, {ignored_h} ignored == expected {want_ignored}")
passed = sum(r[2] for r in rows)
ignored = sum(r[4] for r in rows)
expected_ignored_total = sum(EXPECTED_IGNORED.values())
assert ignored == expected_ignored_total, (
    f"ignored tests must equal the deliberate expectation {expected_ignored_total} "
    f"(EXPECTED_IGNORED={EXPECTED_IGNORED}), got {ignored} ignored across harnesses"
)
assert passed == sum(EXPECTED.values()), (
    f"total passed {passed} != per-harness expected total {sum(EXPECTED.values())}"
)
print(f"cargo test: {passed} passed across {len(rows)} harness rows, per-harness exact pins matched ({ignored} ignored; deliberate EXPECTED_IGNORED={EXPECTED_IGNORED})")
EOF
then die "unit tests summary gate"; fi
ok f"workspace builds, cargo test gate green: per-harness exact expected counts matched ({len(EXPECTED)} rows, {sum(EXPECTED.values())} passed — derived, never hardcoded), 0 failed, 2 ignored (deliberate W1 probe in the lem-proto wire harness + supervisor crash-reset boundary drill; EXPECTED_IGNORED pinned)"

echo "== 1. fresh store, definition + interfaces (M0 §17.1/§17.5) =="
if ! rm -rf store store.hidden artifacts bridge-state; then die "clean runtime roots"; fi
if ! $LEM store init; then die "store init"; fi
if ! $LEM definition commit --store store --from definitions/strata --reason "M0 seed" >/dev/null; then
  die "definition commit"
fi
if ! python3 - store <<'EOF'
import hashlib, re, subprocess, sys
store = sys.argv[1]
def check_lem_date(msg, label):
    ts_lines = re.findall(r"^Lem-Date: (.*)$", msg, re.M)
    assert len(ts_lines) == 1, f"{label}: expected exactly one Lem-Date trailer, got {len(ts_lines)}\n{msg}"
    ts = ts_lines[0]
    m = re.fullmatch(r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})\.(\d{3})Z", ts)
    assert m, f"{label}: Lem-Date not RFC3339-ms YYYY-MM-DDTHH:MM:SS.mmmZ: {ts!r}\n{msg}"
    y, mo, day, hh, mi, ss, ms = (int(g) for g in m.groups())
    assert 2025 <= y <= 2100, f"{label}: Lem-Date year outside 2025..2100: {ts!r}"
    assert 1 <= mo <= 12, f"{label}: Lem-Date month outside 01..12: {ts!r}"
    assert 1 <= day <= 31, f"{label}: Lem-Date day outside 01..31: {ts!r}"
    assert 0 <= hh <= 23, f"{label}: Lem-Date hour outside 00..23: {ts!r}"
    assert 0 <= mi <= 59, f"{label}: Lem-Date minute outside 00..59: {ts!r}"
    assert 0 <= ss <= 59, f"{label}: Lem-Date second outside 00..59: {ts!r}"
    assert 0 <= ms <= 999, f"{label}: Lem-Date millis outside 000..999: {ts!r}"
    return ts
msg = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s%n%n%b"]).decode()
assert msg.splitlines()[0] == "definition: strata updated", msg.splitlines()[0]
assert "actor: cli:operator" in msg, msg
assert "reason: M0 seed" in msg, msg
assert re.search(r"^Lem-Actor: cli:operator$", msg, re.M), msg
check_lem_date(msg, "definition commit")
for rel in ("definitions/strata/definition.toml", "definitions/strata/extract.toml"):
    blob = subprocess.check_output(["git", "-C", store, "show", "HEAD:" + rel])
    rev = hashlib.sha256(blob).hexdigest()[:16]
    assert f"Lem-Revision: {rev}" in msg, f"missing Lem-Revision {rev} for {rel}"
def_blob = subprocess.check_output(["git", "-C", store, "show", "HEAD:definitions/strata/definition.toml"])
ext_blob = subprocess.check_output(["git", "-C", store, "show", "HEAD:definitions/strata/extract.toml"])
# P2/T1 canonical definition unit rev: sha256(definition.toml bytes ++ extract.toml bytes)[:16]
drev = hashlib.sha256(def_blob + ext_blob).hexdigest()[:16]
assert len(drev) == 16 and all(c in "0123456789abcdef" for c in drev)
assert f"Lem-Definition: strata@{drev}" in msg, msg
assert f"Lem-Definition: strata@{hashlib.sha256(def_blob).hexdigest()[:16]}" not in msg, (
    "Lem-Definition trailer must name the unit revision (definition.toml + extract.toml), not definition.toml alone"
)
print("definition commit: subject + actor/reason/Lem-Actor/Lem-Date/Lem-Revision/Lem-Definition (unit hash16) exact")
EOF
then die "definition commit metadata/trailers"; fi
ok "git store init + definition commit (subject + §5.1 trailers exact)"

# §12.5 exit #3 / §5.1: interface/tools.json is committed THROUGH lem-store via
# `lem tools render --store store --commit` (no raw git add/commit bypass).
if ! $LEM tools render --store store --commit --reason "M0 interface rendering" > "$WORK/render-commit.json"; then
  die "tools render --commit"
fi
if ! python3 - "$WORK/render-commit.json" store <<'EOF'
import hashlib, json, re, subprocess, sys
render_json, store = sys.argv[1:3]
def check_lem_date(msg, label):
    ts_lines = re.findall(r"^Lem-Date: (.*)$", msg, re.M)
    assert len(ts_lines) == 1, f"{label}: expected exactly one Lem-Date trailer, got {len(ts_lines)}\n{msg}"
    ts = ts_lines[0]
    m = re.fullmatch(r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})\.(\d{3})Z", ts)
    assert m, f"{label}: Lem-Date not RFC3339-ms YYYY-MM-DDTHH:MM:SS.mmmZ: {ts!r}\n{msg}"
    y, mo, day, hh, mi, ss, ms = (int(g) for g in m.groups())
    assert 2025 <= y <= 2100, f"{label}: Lem-Date year outside 2025..2100: {ts!r}"
    assert 1 <= mo <= 12, f"{label}: Lem-Date month outside 01..12: {ts!r}"
    assert 1 <= day <= 31, f"{label}: Lem-Date day outside 01..31: {ts!r}"
    assert 0 <= hh <= 23, f"{label}: Lem-Date hour outside 00..23: {ts!r}"
    assert 0 <= mi <= 59, f"{label}: Lem-Date minute outside 00..59: {ts!r}"
    assert 0 <= ss <= 59, f"{label}: Lem-Date second outside 00..59: {ts!r}"
    assert 0 <= ms <= 999, f"{label}: Lem-Date millis outside 000..999: {ts!r}"
    return ts
out = json.load(open(render_json, encoding="utf-8"))
assert set(out.keys()) == {"interface", "path", "commit", "revision"}, sorted(out.keys())
assert out["interface"] == "interface/tools.json", out
assert out["path"].endswith("interface/tools.json"), out["path"]
commit = out["commit"]
assert re.fullmatch(r"[0-9a-f]{16}", commit), commit
head_short = subprocess.check_output(["git", "-C", store, "rev-parse", "--short=16", "HEAD"]).decode().strip()
assert commit == head_short, f"render output commit {commit} != HEAD short {head_short}"
msg = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s%n%n%b"]).decode()
assert msg.splitlines()[0] == "interface: tools.json rendering (§5)", msg.splitlines()[0]
assert "actor: cli:operator" in msg, msg
assert "reason: M0 interface rendering" in msg, msg
assert re.search(r"^Lem-Actor: cli:operator$", msg, re.M), msg
check_lem_date(msg, "interface commit")
blob = subprocess.check_output(["git", "-C", store, "show", "HEAD:interface/tools.json"])
rev = hashlib.sha256(blob).hexdigest()[:16]
assert out["revision"] == rev, f"printed revision {out['revision']} != sha256(blob)[:16] {rev}"
assert f"Lem-Revision: {rev}" in msg, f"missing Lem-Revision {rev}\n{msg}"
assert "Lem-Definition:" not in msg, "interface commit must not claim a definition edit"
files = subprocess.check_output(["git", "-C", store, "diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]).decode().split()
assert files == ["interface/tools.json"], f"interface commit touched unexpected files: {files}"
tracked = subprocess.check_output(["git", "-C", store, "ls-files"]).decode().splitlines()
assert "interface/tools.json" in tracked, f"interface/tools.json not tracked: {tracked}"
status = subprocess.check_output(["git", "-C", store, "status", "--porcelain"]).decode()
assert status.strip() == "", f"store left dirty after render --commit: {status}"
print(f"interface commit: lem tools render --commit {commit} — subject/actor/reason/Lem-Actor/Lem-Date/Lem-Revision {rev} exact, 1 file, clean tree")
EOF
then die "tools render --commit metadata/trailers"; fi
if ! $LEM tools list --json > "$WORK/cli-tools.json"; then die "lem tools list --json failed"; fi
if ! diff -u "$WORK/cli-tools.json" store/interface/tools.json >/dev/null; then
  die "store/interface/tools.json != lem tools list --json"
fi
if ! git -C store show HEAD:interface/tools.json > "$WORK/head-tools.json"; then
  die "git show HEAD:interface/tools.json failed"
fi
if ! diff -u "$WORK/head-tools.json" "$WORK/cli-tools.json" >/dev/null; then
  die "committed HEAD:interface/tools.json != lem tools list --json"
fi
ok "interface/tools.json: rendered+committed via lem tools render --commit (§5.1 trailers, 1 file, clean tree), tracked & byte-identical to CLI"

echo "== 2. bridges a/b: same definition, same model (§17.4 duplicate case) =="
# Pure /bin/cat replay fixtures run with a 3.0 s heartbeat so exact record counts cannot be
# broken by an incidental gap under machine load; the gap fixtures keep heartbeat 1.0 and need
# a real gap (asserted tolerantly below).
if ! $LEM bridge new --store store --bridge qwen4-eval-a --definition strata --model unsloth-UD-IQ4_XS \
  --model-sha aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/strata-mixed.log \
  --heartbeat 3.0 --env PATH=/usr/bin:/bin >/dev/null; then die "bridge new qwen4-eval-a"; fi
if ! $LEM bridge new --store store --bridge qwen4-eval-b --definition strata --model unsloth-UD-IQ4_XS \
  --model-sha aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/cr-progress.log \
  --heartbeat 3.0 >/dev/null; then die "bridge new qwen4-eval-b"; fi
if ! $LEM bridge new --store store --bridge gap-c --definition strata --model none \
  --exe /bin/sh --cwd "$PWD" --argv -c --argv 'echo strata generate: dense weights loading; sleep 1.6; echo done' \
  --heartbeat 1.0 >/dev/null; then die "bridge new gap-c"; fi
if ! $LEM bridge new --store store --bridge trap-d --definition strata --model none \
  --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/unless-trap.log --heartbeat 3.0 >/dev/null; then
  die "bridge new trap-d"
fi
if ! $LEM bridge new --store store --bridge silent-d --definition strata --model none \
  --exe /bin/sh --cwd "$PWD" --argv tests/fixtures/silent-60s.sh \
  --env SILENCE_SECS=1.6 --heartbeat 1.0 >/dev/null; then die "bridge new silent-d"; fi
ok "bridges created: qwen4-eval-a/b (same definition+model, replay heartbeat 3.0), gap-c, trap-d (replay 3.0), silent-d"

# §4.5 reserved words + CLI-verb superset + bad slug shapes: refusal must carry the reason,
# exit with the typed usage/bad_args status (2), and NOT create a config.
reject_bad_name() {
  local name="$1" rc=0 out
  out=$($LEM bridge new --store store --bridge "$name" --definition strata --model none \
        --exe /bin/true --cwd "$PWD" --heartbeat 0.5 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "bad bridge name '$name' was accepted"
  [ "$rc" -eq 2 ] || die "bad bridge name '$name' exited $rc, expected typed bad_args exit 2"
  printf '%s\n' "$out" | grep -q "bad bridge name" \
    || die "bridge name '$name' rejected without §4.5 reason: $out"
  [ ! -e "store/bridges/$name" ] || die "rejected bridge name '$name' wrote a config"
}
c64=$(printf 'c%.0s' {1..64}) || die "64-char probe name construction"
[ "${#c64}" -eq 64 ] || die "64-char probe name construction"
len63=$(printf 'a'; printf 'b%.0s' {1..62}) || die "63-char probe name construction"
[ "${#len63}" -eq 63 ] || die "63-char probe name construction"
for bad in list new tune run push set tools mcp help AB -ab .ab _ab a "$c64"; do
  reject_bad_name "$bad"
done

# Accepted boundaries per §4.5 shape: min len 2, max len 63, dot/underscore/dash after first char.
accept_slug() {
  local name="$1" out committed
  if ! out=$($LEM bridge new --store store --bridge "$name" --definition strata --model none \
        --exe /bin/true --cwd "$PWD" --heartbeat 3.0 2>&1); then
    die "accepted slug '$name' failed: $out"
  fi
  printf '%s\n' "$out" | grep -Fq "\"bridge\": \"$name\"" \
    || die "accepted slug '$name' missing from output: $out"
  test -f "store/bridges/$name/desired.toml" || die "accepted slug '$name' not persisted"
  if ! committed=$(git -C store show "HEAD:bridges/$name/desired.toml"); then
    die "committed config for accepted slug '$name' missing"
  fi
  printf '%s\n' "$committed" | grep -Fq "bridge = \"$name\"" \
    || die "accepted slug '$name' not committed with bridge field"
}
accept_slug smoke-ok-1
accept_slug ab
accept_slug 9z
accept_slug "$len63"
accept_slug a.b_c-d
ok "§4.5 slug loop: reserved list/new/tune + CLI verbs run/push/set/tools/mcp/help, len1/len64/leading-dash/leading-dot/leading-underscore/uppercase refused rc=2 with reason & no config; accepted boundaries ab(len2), 9z(digit-first), len63, a.b_c-d (+smoke-ok-1) persisted & committed"

echo "== 3. M1: 3 arg edits + 2 env edits + 1 extraction rule — six mutations, one commit each =="
if ! base_before=$(git -C store rev-parse HEAD); then die "rev-parse HEAD before M1"; fi
if ! c_before=$(git -C store rev-list --count HEAD); then die "commit count before M1"; fi
if ! $LEM bridge set --store store --bridge qwen4-eval-a \
  --argv-append tests/fixtures/no-timestamps.log --reason "M1 arg edit 1: append fixture" >/dev/null; then
  die "M1 bridge set a argv-append"
fi
if ! $LEM bridge set --store store --bridge qwen4-eval-a \
  --env STRATA_SSD_KEEPALIVE=0 --reason "M1 env edit 1: keepalive" >/dev/null; then
  die "M1 bridge set a env keepalive"
fi
if ! $LEM bridge set --store store --bridge qwen4-eval-a \
  --env LEM_TOKEN=secret:demo_token --reason "M1 env edit 2: secret ref" >/dev/null; then
  die "M1 bridge set a env secret ref"
fi
if ! $LEM bridge set --store store --bridge gap-c \
  --argv-append noop-arg-1 --reason "M1 arg edit 2: extra sh arg" >/dev/null; then
  die "M1 bridge set gap-c arg 1"
fi
if ! $LEM bridge set --store store --bridge gap-c \
  --argv-append noop-arg-2 --reason "M1 arg edit 3: second extra sh arg" >/dev/null; then
  die "M1 bridge set gap-c arg 2"
fi
if ! $LEM extract append --store store --name strata --block '[error.oom]
any_of = ["out of memory", "bad_alloc"]
unless = ["no error"]
event = "oom"' --reason "M1 extraction rule edit: error.oom" >/dev/null; then
  die "M1 extract append error.oom"
fi
if ! c_after=$(git -C store rev-list --count HEAD); then die "commit count after M1"; fi
[ "$((c_after - c_before))" -eq 6 ] || die "expected 6 commits, got $((c_after - c_before))"
if ! EXTRACT_COMMIT=$(git -C store rev-parse HEAD); then die "rev-parse extract commit"; fi
if ! python3 - store "$base_before" <<'EOF'
import hashlib, re, subprocess, sys
store, base_before = sys.argv[1], sys.argv[2]
def check_lem_date(msg, label):
    ts_lines = re.findall(r"^Lem-Date: (.*)$", msg, re.M)
    assert len(ts_lines) == 1, f"{label}: expected exactly one Lem-Date trailer, got {len(ts_lines)}\n{msg}"
    ts = ts_lines[0]
    m = re.fullmatch(r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})\.(\d{3})Z", ts)
    assert m, f"{label}: Lem-Date not RFC3339-ms YYYY-MM-DDTHH:MM:SS.mmmZ: {ts!r}\n{msg}"
    y, mo, day, hh, mi, ss, ms = (int(g) for g in m.groups())
    assert 2025 <= y <= 2100, f"{label}: Lem-Date year outside 2025..2100: {ts!r}"
    assert 1 <= mo <= 12, f"{label}: Lem-Date month outside 01..12: {ts!r}"
    assert 1 <= day <= 31, f"{label}: Lem-Date day outside 01..31: {ts!r}"
    assert 0 <= hh <= 23, f"{label}: Lem-Date hour outside 00..23: {ts!r}"
    assert 0 <= mi <= 59, f"{label}: Lem-Date minute outside 00..59: {ts!r}"
    assert 0 <= ss <= 59, f"{label}: Lem-Date second outside 00..59: {ts!r}"
    assert 0 <= ms <= 999, f"{label}: Lem-Date millis outside 000..999: {ts!r}"
    return ts
commits = subprocess.check_output(
    ["git", "-C", store, "rev-list", "--reverse", f"{base_before}..HEAD"]
).decode().split()
assert len(commits) == 6, f"expected 6 mutation commits, got {len(commits)}"
expected = [
    ("bridge qwen4-eval-a: argv +tests/fixtures/no-timestamps.log", "M1 arg edit 1: append fixture"),
    ("bridge qwen4-eval-a: env STRATA_SSD_KEEPALIVE", "M1 env edit 1: keepalive"),
    ("bridge qwen4-eval-a: env LEM_TOKEN", "M1 env edit 2: secret ref"),
    ("bridge gap-c: argv +noop-arg-1", "M1 arg edit 2: extra sh arg"),
    ("bridge gap-c: argv +noop-arg-2", "M1 arg edit 3: second extra sh arg"),
    ("extract: append rule to strata", "M1 extraction rule edit: error.oom"),
]
for sha, (subj, reason) in zip(commits, expected):
    msg = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s%n%n%b", sha]).decode()
    first = msg.splitlines()[0]
    assert first == subj, f"{sha}: subject {first!r}, expected {subj!r}"
    assert "actor: cli:operator" in msg, f"{sha}: missing actor line\n{msg}"
    assert f"reason: {reason}" in msg, f"{sha}: missing reason {reason!r}\n{msg}"
    assert re.search(r"^Lem-Actor: cli:operator$", msg, re.M), f"{sha}: missing Lem-Actor\n{msg}"
    check_lem_date(msg, f"{sha} ({subj})")
    revs = re.findall(r"^Lem-Revision: ([0-9a-f]{16})$", msg, re.M)
    files = subprocess.check_output(
        ["git", "-C", store, "diff-tree", "--no-commit-id", "--name-only", "-r", sha]
    ).decode().split()
    assert files, f"{sha}: no changed files"
    expected_revs = set()
    for f in files:
        blob = subprocess.check_output(["git", "-C", store, "show", f"{sha}:{f}"])
        expected_revs.add(hashlib.sha256(blob).hexdigest()[:16])
    assert set(revs) == expected_revs, f"{sha}: Lem-Revision {revs} != file revisions {expected_revs} for {files}"
    if subj.startswith("extract:") or subj.startswith("definition:"):
        defblob = subprocess.check_output(
            ["git", "-C", store, "show", f"{sha}:definitions/strata/definition.toml"]
        )
        extblob = subprocess.check_output(
            ["git", "-C", store, "show", f"{sha}:definitions/strata/extract.toml"]
        )
        drev = hashlib.sha256(defblob + extblob).hexdigest()[:16]
        assert re.search(rf"^Lem-Definition: strata@{drev}$", msg, re.M), f"{sha}: missing Lem-Definition strata@{drev}\n{msg}"
    else:
        assert "Lem-Definition:" not in msg, f"{sha}: bridge commit carries Lem-Definition\n{msg}"
print("M1: 6 commits — subjects + actor/reason/Lem-Actor/Lem-Date/Lem-Revision(/Lem-Definition) exact")
EOF
then die "M1 commit matrix"; fi
ok "M1: 3 arg edits + 2 env edits + 1 extraction rule = 6 commits; subjects + trailers exact"

echo "== 4. push bundles; secrets stay references in git and in the bundle (§4.4) =="
grep -q "secret:demo_token" store/bridges/qwen4-eval-a/desired.toml || die "secret ref in git config"
grep_no_match "plaintext secret in git" store "lem-demo-value" -F
if ! mkdir -p bridge-state/secrets; then die "mkdir bridge-state/secrets"; fi
if ! printf 'lem-demo-value' > bridge-state/secrets/demo_token; then die "write secrets/demo_token"; fi
if ! chmod 400 bridge-state/secrets/demo_token; then die "chmod secrets/demo_token"; fi
for b in qwen4-eval-a qwen4-eval-b gap-c trap-d silent-d; do
  if ! $LEM bridge push --store store --state bridge-state --bridge "$b" > "$WORK/push-$b.json"; then
    die "bridge push $b"
  fi
  test -f "bridge-state/bridges/$b/bundle.json" || die "bundle missing for $b"
done
grep_no_match "secret value in a bundle" bridge-state/bridges "lem-demo-value" -F
ok "bundles persisted (atomic) for 5 bridges; secrets are references in git and bundles (§4.4)"

echo "== 5. runs: a (mixed+nots), b (cr), c (gap), trap, silent — §13 M0 acceptance =="
run_online() {
  local bridge="$1" reason="$2" outfile="$3"
  if ! $LEM bridge run --store store --state bridge-state --artifacts artifacts \
        --bridge "$bridge" --online --reason "$reason" > "$WORK/$outfile"; then
    cat "$WORK/$outfile" >&2 || true
    die "online run $bridge"
  fi
}
run_artifact_sha() {
  python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["artifact_sha256"])' "$1"
}
run_online qwen4-eval-a "M0 run a" run-a-online.json
run_online qwen4-eval-b "M0 run b" run-b-online.json
run_online gap-c "M0 run c" run-gap-online.json
run_online trap-d "M0 run trap" run-trap-online.json
run_online silent-d "M0 run silent" run-silent-online.json
if ! ART_A=$(run_artifact_sha "$WORK/run-a-online.json"); then die "artifact_sha256 parse: run a"; fi
if ! ART_B=$(run_artifact_sha "$WORK/run-b-online.json"); then die "artifact_sha256 parse: run b"; fi
if ! ART_C=$(run_artifact_sha "$WORK/run-gap-online.json"); then die "artifact_sha256 parse: run gap-c"; fi
if ! ART_T=$(run_artifact_sha "$WORK/run-trap-online.json"); then die "artifact_sha256 parse: run trap-d"; fi
if ! ART_S=$(run_artifact_sha "$WORK/run-silent-online.json"); then die "artifact_sha256 parse: run silent-d"; fi
F_A="artifacts/${ART_A:0:2}/$ART_A.jsonl"
F_B="artifacts/${ART_B:0:2}/$ART_B.jsonl"
F_C="artifacts/${ART_C:0:2}/$ART_C.jsonl"
F_T="artifacts/${ART_T:0:2}/$ART_T.jsonl"
F_S="artifacts/${ART_S:0:2}/$ART_S.jsonl"
for sha in "$ART_A" "$ART_B" "$ART_C" "$ART_T" "$ART_S"; do
  f="artifacts/${sha:0:2}/$sha.jsonl"
  test -f "$f" || die "artifact missing: $sha"
  [ "$(sha256sum "$f" | awk '{print $1}')" = "$sha" ] || die "artifact sha mismatch: $sha"
done
[ "$ART_A" != "$ART_B" ] || die "artifact collision between qwen4-eval-a and -b"
[ "$(printf '%s\n' "$ART_A" "$ART_B" "$ART_C" "$ART_T" "$ART_S" | sort -u | wc -l)" -eq 5 ] \
  || die "artifact sha collision across runs"
ok "content-addressed artifacts (sha256(file)==name), 5 distinct runs, no a/b collision"

# V5: exact record assertions for the mixed+no-timestamps fixture run (qwen4-eval-a).
if ! python3 - "$F_A" store/bridges/qwen4-eval-a/desired.toml store/definitions/strata/definition.toml \
    store/definitions/strata/extract.toml \
    tests/fixtures/strata-mixed.log tests/fixtures/no-timestamps.log <<'EOF'
import datetime, hashlib, json, re, sys, time
F_A, desired_path, def_path, ext_path, strata_fixture, nots_fixture = sys.argv[1:7]
recs = [json.loads(l) for l in open(F_A, encoding="utf-8") if l.strip()]
assert len(recs) == 24, f"expected 24 records (20 mixed + 4 no-timestamp), got {len(recs)}"
assert all(r.get("kind") == "line" for r in recs), "non-line record in a plain fixture run"
assert [r["seq"] for r in recs] == list(range(1, len(recs) + 1)), "seq must be 1..N with no gaps"

# Raw bytes are never rewritten: raws EQUAL the /bin/cat concatenation of strata-mixed + no-timestamps
# line-for-line, including the blank line and the no-native-timestamp lines (not selected lines).
sm_bytes = open(strata_fixture, "rb").read()
nots_bytes = open(nots_fixture, "rb").read()
assert sm_bytes.endswith(b"\n") and nots_bytes.endswith(b"\n"), "fixtures end with newline"
sm_lines = sm_bytes.decode("utf-8").splitlines()
nots_lines = nots_bytes.decode("utf-8").splitlines()
expected_raws = sm_lines + nots_lines
assert len(sm_lines) == 20 and len(nots_lines) == 4 and len(expected_raws) == 24, (len(sm_lines), len(nots_lines))
assert [r["raw"] for r in recs] == expected_raws, (
    f"raws must equal fixture content line-for-line (strata-mixed then no-timestamps); got {[r['raw'] for r in recs]}"
)
assert [r["raw"] for r in recs[:20]] == sm_lines and [r["raw"] for r in recs[20:]] == nots_lines

# ingest_ts: RFC3339 with ms, full date/time field ranges, and within ±120 s of wall clock now.
ts_re = re.compile(r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})\.(\d{3})Z$")
now_epoch = time.time()
for r in recs:
    ts = r["ingest_ts"]
    m = ts_re.match(ts)
    assert m, f"ingest_ts not RFC3339 with ms: {ts}"
    y, mo, day, hh, mi, ss, ms = (int(g) for g in m.groups())
    assert 2025 <= y <= 2100, f"ingest_ts year out of sanity window: {ts}"
    assert 1 <= mo <= 12, f"ingest_ts month out of range: {ts}"
    assert 1 <= day <= 31, f"ingest_ts day out of range: {ts}"
    assert 0 <= hh <= 23, f"ingest_ts hour out of range: {ts}"
    assert 0 <= mi <= 59, f"ingest_ts minute out of range: {ts}"
    assert 0 <= ss <= 59, f"ingest_ts second out of range: {ts}"
    assert 0 <= ms <= 999, f"ingest_ts ms out of range: {ts}"
    dt = datetime.datetime.strptime(ts, "%Y-%m-%dT%H:%M:%S.%fZ").replace(tzinfo=datetime.timezone.utc)
    delta = abs(dt.timestamp() - now_epoch)
    assert delta <= 120, f"ingest_ts {ts} outside ±120 s of now (delta {delta:.1f}s)"
monos = [r["mono_ns"] for r in recs]
assert all(isinstance(x, int) for x in monos)
assert all(a < b for a, b in zip(monos, monos[1:])), "mono_ns not strictly increasing"

desired_rev = hashlib.sha256(open(desired_path, "rb").read()).hexdigest()[:16]
def_bytes = open(def_path, "rb").read()
ext_bytes = open(ext_path, "rb").read()
# P2/T1 canonical definition revision: sha256(definition.toml bytes ++ extract.toml bytes)[:16]
definition_rev = hashlib.sha256(def_bytes + ext_bytes).hexdigest()[:16]
assert len(definition_rev) == 16 and all(c in "0123456789abcdef" for c in definition_rev)
assert definition_rev != hashlib.sha256(def_bytes).hexdigest()[:16], (
    "definition_rev must cover the unit (definition.toml + extract.toml), not definition.toml alone"
)
assert all(r["engine_id"] == "qwen4-eval-a" for r in recs)
assert all(r["config_rev"] == desired_rev for r in recs), "config_rev mismatch"
assert all(r["definition_rev"] == definition_rev for r in recs), (
    "definition_rev mismatch vs sha256(definition.toml ++ extract.toml)[:16]"
)
assert all("update_idx" not in r for r in recs), "plain line records must omit update_idx 0"
run_ids = {r["run_id"] for r in recs}
assert len(run_ids) == 1 and all(run_ids), f"run_id set: {run_ids}"

# Native timestamps detected purely from the spec: exactly the 3 matching lines.
native = [r for r in recs if r["ts_source"] == "native"]
assert len(native) == 3, f"expected 3 native-ts lines, got {len(native)}"
run_date = recs[0]["ingest_ts"][:10]
native_seen = []
for r in native:
    raw = r["raw"]
    assert "ts_native" in r and r["ts_native"], f"native record missing ts_native: {raw}"
    if raw.startswith("[strata] 2026-10-07 21:43:08"):
        assert r["ts_native"] == "2026-10-07T21:43:08Z", raw
    elif raw.startswith("[strata] 2026-10-07 21:58:26"):
        assert r["ts_native"] == "2026-10-07T21:58:26Z", raw
    elif raw == "13:10:51.123 reload tick":
        assert r["ts_native"] == f"{run_date}T13:10:51.123Z", raw
    else:
        raise AssertionError(f"unexpected native line: {raw}")
    native_seen.append(raw)
assert len(native_seen) == 3

# Every non-native line carries ts_source=ingest and NO ts_native key.
ingest = [r for r in recs if r["ts_source"] == "ingest"]
assert len(ingest) == 21, f"expected 21 ingest lines, got {len(ingest)}"
assert all("ts_native" not in r for r in ingest), "ingest record carries ts_native"
assert all(r["ts_source"] in ("native", "ingest") for r in recs)

# The 4 lines from no-timestamps.log: ingest source, no ts_native, in fixture order.
nots_starts = [
    "strata serve: engine warm, no native timestamps",
    "strata generate: the SSD is kept awake",
    "strata verify: captured the 1-token window",
    "strata serve: prompt 4096 tokens",
]
nots = recs[20:]
assert len(nots) == 4, f"expected 4 no-timestamps lines, got {len(nots)}"
assert [r["raw"] for r in nots] == nots_lines, "no-timestamps raws mismatch fixture"
assert all(r["raw"].startswith(p) for r, p in zip(nots, nots_starts)), "no-timestamps line order/content"
assert all(r["ts_source"] == "ingest" and "ts_native" not in r for r in nots)

# All 4 decode tok/s metric captures, in artifact order.
tps = [r["fields"]["decode_toks_per_s"] for r in recs if "fields" in r and "decode_toks_per_s" in r["fields"]]
assert tps == [50.0, 81.4, 52.5, 50.0], f"decode_toks_per_s captures: {tps}"

# WARNING maps to warn via value_map.
warns = [r for r in recs if r["raw"].startswith("WARNING ")]
assert len(warns) == 1 and warns[0]["level"] == "warn", f"WARNING mapping: {warns}"
assert sum(1 for r in recs if r["level"] == "warn") == 1
assert warns[0]["raw"] == "WARNING expert cache over quota, trimming"

# Exactly two vram_free_gib captures: {20.68, 19.61}.
vram = [r["fields"]["vram_free_gib"] for r in recs if "fields" in r and "vram_free_gib" in r["fields"]]
assert vram == [20.68, 19.61], f"vram captures: {vram}"
assert set(vram) == {20.68, 19.61} and len(vram) == 2

# OOM event on the one CUDA OOM line; the 'no error' trap lines stay level=info, no event.
oom = [r for r in recs if r.get("event") == "oom"]
assert len(oom) == 1 and oom[0]["level"] == "error", f"oom event wrong: {oom}"
assert oom[0]["raw"] == "strata serve: CUDA error: out of memory allocating 2048 MiB on CUDA0"
trap_lines = [r for r in recs if "no error" in r["raw"]]
assert trap_lines and all(r["level"] == "info" and r.get("event") != "oom" for r in trap_lines), (
    f"unless-clause failed / trap not info: {trap_lines}"
)
# model_loaded typed event: exactly one, seconds 1.8.
loaded = [r for r in recs if r.get("event") == "model_loaded"]
assert len(loaded) == 1 and loaded[0]["raw"].startswith("strata-vision: model files loaded in 1.8 s")
assert abs(loaded[0]["fields"]["seconds"] - 1.8) < 1e-9, loaded

# blank line preserved as raw "" with seq 3
assert recs[2]["raw"] == "" and recs[2]["level"] == "info"
print("records", len(recs), "exact: seq 1..24, raws == 20 mixed + 4 no-ts fixture lines, ingest_ts ranges in 2026 + ±120s, native=3, ingest=21, tok/s", tps, "vram", vram)
EOF
then die "record assertions"; fi
ok "M0: 24 records exact — seq 1..24, raws EQUAL /bin/cat fixture content line-for-line (20 mixed + 4 no-ts), definition_rev == sha256(definition.toml++extract.toml)[:16], plain lines omit update_idx 0, ingest_ts month/day/hour/min/sec ranges + within ±120s of now, mono_ns increasing, native ts values, ingest no ts_native, tok/s [50.0,81.4,52.5,50.0], WARNING→warn, vram {20.68,19.61}, traps level=info"

# §6.1: cr file → ONE seq (=1), many update events; raws line-for-line from fixture.
if ! python3 - "$F_B" tests/fixtures/cr-progress.log <<'EOF'
import json, sys
F_B, fixture = sys.argv[1], sys.argv[2]
recs = [json.loads(l) for l in open(F_B, encoding="utf-8") if l.strip()]
data = open(fixture, "rb").read()
parts = [p.decode("utf-8") for p in data.replace(b"\n", b"").split(b"\r") if p]
assert len(parts) == 400, f"fixture parts: {len(parts)}"
assert len(recs) == len(parts), f"expected {len(parts)} records, got {len(recs)}"
assert all(r["seq"] == 1 for r in recs), "all \\r rewrites must share seq == 1"
assert [r["kind"] for r in recs] == ["line"] + ["update"] * (len(parts) - 1)
assert [r["raw"] for r in recs] == parts, "raw updates do not match fixture order"
# P2/T1 update_idx: 0 omitted on the physical line's first record; n for the n-th \r update.
assert "update_idx" not in recs[0], "first record of the physical line must omit update_idx 0"
assert [r["update_idx"] for r in recs[1:]] == list(range(1, len(parts))), "n-th \\r update must carry update_idx n"
assert all(
    isinstance(r["definition_rev"], str) and len(r["definition_rev"]) == 16 for r in recs
), "definition_rev must be a 16-char hash string on every record"
print("cr records", len(recs), "one seq=1, 1 line +", len(parts) - 1, "update events; update_idx 0 omitted then 1..N-1")
EOF
then die "cr assertions"; fi
ok "M0: 400 \\r updates on one line = one seq (==1), 1 line + 399 update events, raws match fixture; update_idx 0 omitted then 1..399 (dedup key §4.4) (§6.1)"

# §6 gap marker (gap-c): ≥1 contiguous Gap between Line* ... Line*, raw=="", idle_s >= heartbeat_s,
# distinct contiguous seqs, level=gap, ts_source=ingest, no event/ts_native/fields. The gap is
# needed, but the exact count is tolerant (a slow host may emit extra contiguous gaps).
if ! python3 - "$F_C" store/bridges/gap-c/desired.toml <<'EOF'
import json, re, sys
recs = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
desired = open(sys.argv[2], encoding="utf-8").read()
m = re.search(r"^heartbeat_s\s*=\s*([0-9.]+)\s*$", desired, re.M)
assert m, "heartbeat_s missing from desired.toml"
heartbeat = float(m.group(1))
kinds = [r["kind"] for r in recs]
assert len(recs) >= 3, f"expected Line + ≥1 Gap + Line, got {len(recs)} records: {kinds}"
assert kinds[0] == "line" and kinds[-1] == "line", f"must start/end with a line: {kinds}"
gaps = recs[1:-1]
assert gaps and all(r["kind"] == "gap" for r in gaps), f"gaps must be contiguous between lines: {kinds}"
assert [r["seq"] for r in recs] == list(range(1, len(recs) + 1)), "seq must be distinct and contiguous 1..N"
# §4.4/W3: gap records and plain lines both carry update_idx 0, omitted on the wire.
assert all("update_idx" not in r for r in recs), "gap/plain line records must omit update_idx 0 (§4.4/W3)"
assert all(
    isinstance(r.get("definition_rev"), str) and len(r["definition_rev"]) == 16 for r in recs
), "gap run records must carry hash16 definition_rev (§6)"
for gap in gaps:
    assert gap["level"] == "gap", f"gap level: {gap['level']}"
    assert gap["raw"] == "", f"gap raw must be empty: {gap['raw']!r}"
    assert gap["ts_source"] == "ingest" and "ts_native" not in gap and "event" not in gap, gap
    assert "fields" not in gap, f"gap must not carry extracted fields: {gap}"
    assert isinstance(gap.get("idle_s"), (int, float)) and gap["idle_s"] >= heartbeat, (
        f"idle_s {gap.get('idle_s')} < heartbeat_s {heartbeat}"
    )
assert recs[0]["raw"] == "strata generate: dense weights loading"
assert recs[-1]["raw"] == "done"
print(f"gap-c: Line + {len(gaps)} contiguous Gap(s) + Line, seqs 1..{len(recs)} distinct, idle_s>=heartbeat {heartbeat}, level=gap raw='' ts_source=ingest no event/ts_native, no update_idx key (all records), definition_rev hash16")
EOF
then die "gap marker assertions"; fi
ok "M0: silence emits Line→Gap+(≥1 contiguous)→Line marker (raw='', ts_source=ingest, no event/ts_native, idle_s>=heartbeat_s, seqs 1..N distinct, level=gap) (§6)"

# V7: tests/fixtures/silent-60s.sh exercised as a dedicated scaled mini-run.
# Tolerant on gap count, strict on every gap field (same asserts as gap-c) + model_loaded event.
if ! python3 - "$F_S" store/bridges/silent-d/desired.toml <<'EOF'
import json, re, sys
recs = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
desired = open(sys.argv[2], encoding="utf-8").read()
m = re.search(r"^heartbeat_s\s*=\s*([0-9.]+)\s*$", desired, re.M)
assert m and "SILENCE_SECS" in desired, "silent bridge must set SILENCE_SECS + heartbeat_s"
heartbeat = float(m.group(1))
assert re.search(r'^SILENCE_SECS\s*=\s*"\d+(\.\d+)?\s*"\s*$', desired, re.M) or 'SILENCE_SECS = "1.6"' in desired, desired
kinds = [r["kind"] for r in recs]
assert len(recs) >= 3, f"expected Line + ≥1 Gap + Line, got {len(recs)} records: {kinds}"
assert kinds[0] == "line" and kinds[-1] == "line", f"must start/end with a line: {kinds}"
gaps = recs[1:-1]
assert gaps and all(r["kind"] == "gap" for r in gaps), f"gaps must be contiguous between lines: {kinds}"
assert [r["seq"] for r in recs] == list(range(1, len(recs) + 1)), "seq must be distinct and contiguous 1..N"
# §4.4/W3: gap records and plain lines both omit update_idx 0 on the wire.
assert all("update_idx" not in r for r in recs), "gap/plain line records must omit update_idx 0 (§4.4/W3)"
assert all(
    isinstance(r.get("definition_rev"), str) and len(r["definition_rev"]) == 16 for r in recs
), "gap run records must carry hash16 definition_rev (§6)"
for gap in gaps:
    assert gap["level"] == "gap", f"gap level: {gap['level']}"
    assert gap["raw"] == "", f"gap raw must be empty: {gap['raw']!r}"
    assert gap["ts_source"] == "ingest" and "ts_native" not in gap and "event" not in gap, gap
    assert "fields" not in gap, f"gap must not carry extracted fields: {gap}"
    assert isinstance(gap.get("idle_s"), (int, float)) and gap["idle_s"] >= heartbeat, (
        f"idle_s {gap.get('idle_s')} < heartbeat_s {heartbeat}"
    )
assert recs[0]["raw"] == "strata generate: dense weights loading"
last = recs[-1]
assert last["raw"] == "strata-vision: model files loaded in 1.7 s"
assert last.get("event") == "model_loaded", last
assert abs(last["fields"]["seconds"] - 1.7) < 1e-9, last
print(f"silent-60s.sh (SILENCE_SECS scaled, heartbeat {heartbeat}): Line + {len(gaps)} Gap(s) + Line; gap idle_s>=heartbeat, level=gap raw='' ts_source=ingest no event/ts_native; load 1.7s event")
EOF
then die "silent-60s.sh mini-run assertions"; fi
ok "M0 §17.6: tests/fixtures/silent-60s.sh scaled mini-run emits ≥1 contiguous gap (same field asserts as gap-c) and keeps model_loaded 1.7 s event"

# V6: [error.oom] any_of + unless trap with a genuine any_of token, plus any_of-only sibling.
if ! python3 - "$F_T" <<'EOF'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
assert len(recs) == 2 and [r["seq"] for r in recs] == [1, 2], recs
assert all(r["kind"] == "line" for r in recs), "trap fixture replay emitted non-line records"
r0, r1 = recs
assert r0["raw"] == "strata serve: CUDA error: out of memory allocating 1024 MiB (no error reported)"
assert "out of memory" in r0["raw"] and "no error" in r0["raw"]
assert r0["level"] == "info", f"unless clause did not excuse any_of token / wrong level: {r0}"
assert r0.get("event") is None, f"trap line became an event: {r0}"
assert r1["raw"] == "strata serve: CUDA error: out of memory allocating 2048 MiB on CUDA0"
assert "out of memory" in r1["raw"] and "no error" not in r1["raw"]
assert r1["level"] == "error" and r1.get("event") == "oom", f"any_of-only sibling did not fire: {r1}"
assert sum(1 for r in recs if r.get("event") == "oom") == 1
print("unless trap: line 1 any_of+unless excused (level=info, no oom), line 2 any_of-only fires error+oom")
EOF
then die "unless trap assertions"; fi
ok "M0 §7: [error.oom] any_of+unless trap genuinely excused (level=info, no event), any_of-only sibling fires oom"

# V4: run record exact cross-links (log ↔ config_rev ↔ definition_rev ↔ artifact sha ↔ run_id).
if ! python3 - "$F_A" store/bridges/qwen4-eval-a/history/index.jsonl \
    store/bridges/qwen4-eval-a/desired.toml store/definitions/strata/definition.toml \
    store/definitions/strata/extract.toml store <<'EOF'
import hashlib, json, re, subprocess, sys
F_A, idx_path, desired_path, def_path, ext_path, store = sys.argv[1:7]
def check_lem_date(msg, label):
    ts_lines = re.findall(r"^Lem-Date: (.*)$", msg, re.M)
    assert len(ts_lines) == 1, f"{label}: expected exactly one Lem-Date trailer, got {len(ts_lines)}\n{msg}"
    ts = ts_lines[0]
    m = re.fullmatch(r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})\.(\d{3})Z", ts)
    assert m, f"{label}: Lem-Date not RFC3339-ms YYYY-MM-DDTHH:MM:SS.mmmZ: {ts!r}\n{msg}"
    y, mo, day, hh, mi, ss, ms = (int(g) for g in m.groups())
    assert 2025 <= y <= 2100, f"{label}: Lem-Date year outside 2025..2100: {ts!r}"
    assert 1 <= mo <= 12, f"{label}: Lem-Date month outside 01..12: {ts!r}"
    assert 1 <= day <= 31, f"{label}: Lem-Date day outside 01..31: {ts!r}"
    assert 0 <= hh <= 23, f"{label}: Lem-Date hour outside 00..23: {ts!r}"
    assert 0 <= mi <= 59, f"{label}: Lem-Date minute outside 00..59: {ts!r}"
    assert 0 <= ss <= 59, f"{label}: Lem-Date second outside 00..59: {ts!r}"
    assert 0 <= ms <= 999, f"{label}: Lem-Date millis outside 000..999: {ts!r}"
    return ts
lines = [json.loads(l) for l in open(idx_path, encoding="utf-8") if l.strip()]
opens = [l for l in lines if l["kind"] == "open"]
closes = [l for l in lines if l["kind"] == "close"]
assert len(opens) == 1 and len(closes) == 1, f"expected one open/close pair, got {len(opens)}/{len(closes)}"
o, c = opens[-1], closes[-1]
recs = [json.loads(l) for l in open(F_A, encoding="utf-8") if l.strip()]
run_id = o["run_id"]
assert o["run_id"] == c["run_id"] == recs[0]["run_id"], "run_id mismatch"
assert o["engine_id"] == c["engine_id"] == recs[0]["engine_id"] == "qwen4-eval-a", "engine_id != bridge name"

desired_bytes = open(desired_path, "rb").read()
desired_rev = hashlib.sha256(desired_bytes).hexdigest()[:16]
assert o["config_rev"] == desired_rev, f"config_rev {o['config_rev']} != sha256(desired.toml)[:16] {desired_rev}"
def_bytes = open(def_path, "rb").read()
ext_bytes = open(ext_path, "rb").read()
# P2/T1 canonical definition rev: sha256(definition.toml bytes ++ extract.toml bytes)[:16]
unit_rev = hashlib.sha256(def_bytes + ext_bytes).hexdigest()[:16]
assert len(unit_rev) == 16 and all(c in "0123456789abcdef" for c in unit_rev)
assert unit_rev != hashlib.sha256(def_bytes).hexdigest()[:16], "unit rev must cover both files"
assert isinstance(o["definition_rev"], str) and o["definition_rev"] == unit_rev, (
    f"definition_rev {o['definition_rev']} != sha256(definition.toml ++ extract.toml)[:16] {unit_rev}"
)
assert recs[0]["definition_rev"] == unit_rev, "log record definition_rev disagrees with run open"

artifact_bytes = open(F_A, "rb").read()
artifact_sha = hashlib.sha256(artifact_bytes).hexdigest()
assert c["artifact_sha256"] == artifact_sha == F_A.split("/")[-1].removesuffix(".jsonl"), (
    f"artifact_sha256 {c['artifact_sha256']} != sha256(artifact) {artifact_sha}"
)
assert F_A == f"artifacts/{artifact_sha[:2]}/{artifact_sha}.jsonl", F_A
artifact_line_count = sum(1 for l in artifact_bytes.splitlines() if l.strip())
assert c["records"] == artifact_line_count == len(recs), (
    f"close records {c['records']} != artifact lines {artifact_line_count} != parsed {len(recs)}"
)
assert c["exit_code"] == 0 and c["crash_class"] == "ok", c
assert o["model_sha256"] == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
assert o["engine_path"] == "/bin/cat"

meta_path = f"{store}/bridges/qwen4-eval-a/history/runs/{run_id}/meta.json"
meta = json.load(open(meta_path, encoding="utf-8"))
assert meta["open"] == o and meta["close"] == c, "meta.json disagrees with index.jsonl"

# The run record commit itself carries the §5.1 metadata + content-addressed trailers.
log = subprocess.check_output(["git", "-C", store, "log", "--format=%H\t%s"]).decode().splitlines()
matches = [l for l in log if f"run {run_id}:" in l]
assert len(matches) == 1, f"run commit for {run_id}: {matches}"
sha = matches[0].split("\t")[0]
msg = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s%n%n%b", sha]).decode()
assert msg.splitlines()[0].startswith(f"run {run_id}:"), msg
assert "actor: cli:operator" in msg, msg
assert "reason: M0 run a" in msg, msg
assert re.search(r"^Lem-Actor: cli:operator$", msg, re.M), msg
check_lem_date(msg, f"run {run_id}")
idx_rev = hashlib.sha256(open(idx_path, "rb").read()).hexdigest()[:16]
meta_rev = hashlib.sha256(open(meta_path, "rb").read()).hexdigest()[:16]
assert f"Lem-Revision: {idx_rev}" in msg, "index revision trailer missing"
assert f"Lem-Revision: {meta_rev}" in msg, "meta revision trailer missing"
assert "Lem-Definition:" not in msg, "run commit must not claim definition edit"
print(f"run record bound: run_id={run_id} config_rev={o['config_rev']} def_rev={o['definition_rev']} artifact={artifact_sha[:16]}… records={c['records']}")
EOF
then die "run record binding"; fi
ok "M0: run record exact cross-links — open config_rev/definition_rev (sha256(definition.toml++extract.toml)[:16]), close artifact_sha256/records/run_id/engine_id, meta + commit trailers"

# §4.5 multiplicity depth: the duplicate bridge qwen4-eval-b gets the SAME run-record
# cross-link checks as a, plus proof that the two identical (definition, model) bridges have
# distinct config revisions, artifacts, store paths/in, bridge-state dirs/WALs/rendered
# argv, while definition_rev + model sha are equal; and §5.3: git never holds artifacts or
# raw log jsonl blobs (only §5.1 history/index.jsonl metadata).
if ! python3 - "$F_A" "$F_B" store "$WORK/push-qwen4-eval-a.json" "$WORK/push-qwen4-eval-b.json" <<'EOF'
import hashlib, json, os, re, subprocess, sys
F_A, F_B, store, push_a_json, push_b_json = sys.argv[1:6]

def check_lem_date(msg, label):
    ts_lines = re.findall(r"^Lem-Date: (.*)$", msg, re.M)
    assert len(ts_lines) == 1, f"{label}: expected exactly one Lem-Date trailer, got {len(ts_lines)}\n{msg}"
    ts = ts_lines[0]
    m = re.fullmatch(r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})\.(\d{3})Z", ts)
    assert m, f"{label}: Lem-Date not RFC3339-ms YYYY-MM-DDTHH:MM:SS.mmmZ: {ts!r}\n{msg}"
    y, mo, day, hh, mi, ss, ms = (int(g) for g in m.groups())
    assert 2025 <= y <= 2100, f"{label}: Lem-Date year outside 2025..2100: {ts!r}"
    assert 1 <= mo <= 12, f"{label}: Lem-Date month outside 01..12: {ts!r}"
    assert 1 <= day <= 31, f"{label}: Lem-Date day outside 01..31: {ts!r}"
    assert 0 <= hh <= 23, f"{label}: Lem-Date hour outside 00..23: {ts!r}"
    assert 0 <= mi <= 59, f"{label}: Lem-Date minute outside 00..59: {ts!r}"
    assert 0 <= ss <= 59, f"{label}: Lem-Date second outside 00..59: {ts!r}"
    assert 0 <= ms <= 999, f"{label}: Lem-Date millis outside 000..999: {ts!r}"
    return ts

def index(bridge):
    p = f"{store}/bridges/{bridge}/history/index.jsonl"
    lines = [json.loads(l) for l in open(p, encoding="utf-8") if l.strip()]
    return [l for l in lines if l["kind"] == "open"], [l for l in lines if l["kind"] == "close"]

def def_unit_rev():
    # P2/T1 canonical definition revision: sha256(definition.toml bytes ++ extract.toml bytes)[:16]
    def_b = open(f"{store}/definitions/strata/definition.toml", "rb").read()
    ext_b = open(f"{store}/definitions/strata/extract.toml", "rb").read()
    rev = hashlib.sha256(def_b + ext_b).hexdigest()[:16]
    assert len(rev) == 16 and all(c in "0123456789abcdef" for c in rev)
    return rev

def check_run(bridge, f_artifact, opens, closes, reason_text):
    assert len(opens) == 1 and len(closes) == 1, f"{bridge}: expected one open/close, got {len(opens)}/{len(closes)}"
    o, c = opens[0], closes[0]
    recs = [json.loads(l) for l in open(f_artifact, encoding="utf-8") if l.strip()]
    run_id = o["run_id"]
    assert o["run_id"] == c["run_id"] == recs[0]["run_id"], f"{bridge}: run_id mismatch"
    assert o["engine_id"] == c["engine_id"] == recs[0]["engine_id"] == bridge, f"{bridge}: engine_id != bridge name"
    desired = f"{store}/bridges/{bridge}/desired.toml"
    desired_rev = hashlib.sha256(open(desired, "rb").read()).hexdigest()[:16]
    assert o["config_rev"] == desired_rev, f"{bridge}: config_rev {o['config_rev']} != {desired_rev}"
    assert o["definition_rev"] == def_unit_rev(), (
        f"{bridge}: definition_rev {o['definition_rev']} != sha256(definition.toml ++ extract.toml)[:16] {def_unit_rev()}"
    )
    assert recs[0]["definition_rev"] == o["definition_rev"], f"{bridge}: record definition_rev mismatch"
    assert o["model_sha256"] == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" and o["engine_path"] == "/bin/cat", o
    art_bytes = open(f_artifact, "rb").read()
    art_sha = hashlib.sha256(art_bytes).hexdigest()
    assert c["artifact_sha256"] == art_sha == os.path.basename(f_artifact).removesuffix(".jsonl"), (
        f"{bridge}: artifact_sha256 mismatch"
    )
    assert c["records"] == len(recs) == sum(1 for l in art_bytes.splitlines() if l.strip()), f"{bridge}: record count mismatch"
    assert c["exit_code"] == 0 and c["crash_class"] == "ok", c
    meta_path = f"{store}/bridges/{bridge}/history/runs/{run_id}/meta.json"
    meta = json.load(open(meta_path, encoding="utf-8"))
    assert meta["open"] == o and meta["close"] == c, f"{bridge}: meta.json disagrees with index"
    log = subprocess.check_output(["git", "-C", store, "log", "--format=%H\t%s"]).decode().splitlines()
    matches = [l for l in log if f"run {run_id}:" in l]
    assert len(matches) == 1, f"{bridge}: run commit count {matches}"
    sha = matches[0].split("\t")[0]
    msg = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s%n%n%b", sha]).decode()
    assert msg.splitlines()[0].startswith(f"run {run_id}:"), msg
    assert "actor: cli:operator" in msg, msg
    assert f"reason: {reason_text}" in msg, f"{bridge}: reason {reason_text!r} missing\n{msg}"
    assert re.search(r"^Lem-Actor: cli:operator$", msg, re.M), msg
    check_lem_date(msg, bridge)
    idx_rev = hashlib.sha256(open(f"{store}/bridges/{bridge}/history/index.jsonl", "rb").read()).hexdigest()[:16]
    meta_rev = hashlib.sha256(open(meta_path, "rb").read()).hexdigest()[:16]
    assert f"Lem-Revision: {idx_rev}" in msg and f"Lem-Revision: {meta_rev}" in msg, f"{bridge}: revision trailers missing\n{msg}"
    assert "Lem-Definition:" not in msg, f"{bridge}: run commit claims definition edit\n{msg}"
    return o, c, recs

a_opens, a_closes = index("qwen4-eval-a")
b_opens, b_closes = index("qwen4-eval-b")
a_o, a_c, a_recs = check_run("qwen4-eval-a", F_A, a_opens, a_closes, "M0 run a")
b_o, b_c, b_recs = check_run("qwen4-eval-b", F_B, b_opens, b_closes, "M0 run b")

# Same definition + same model, distinct config revisions + distinct artifacts + distinct configs.
unit_rev = def_unit_rev()
assert a_o["definition_rev"] == b_o["definition_rev"] == unit_rev, (
    f"definition_rev differs: a {a_o['definition_rev']} vs b {b_o['definition_rev']} vs unit {unit_rev}"
)
assert a_o["model_sha256"] == b_o["model_sha256"] == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "model sha must be equal for a/b"
assert a_o["engine_path"] == b_o["engine_path"] == "/bin/cat"
assert a_o["config_rev"] != b_o["config_rev"], "a/b config_rev must differ (argv/env edits on a)"
assert a_c["artifact_sha256"] != b_c["artifact_sha256"], "a/b artifact sha must differ"
assert len(a_recs) == 24 and len(b_recs) == 400 and a_c["records"] != b_c["records"]

# Separate bridge-state dirs for both: own rendered status, bundle, WAL dir and WAL file;
# nothing shared across the two names; WAL records carry their own engine_id and raws.
dir_a = "bridge-state/bridges/qwen4-eval-a"
dir_b = "bridge-state/bridges/qwen4-eval-b"
assert os.path.isdir(dir_a) and os.path.isdir(dir_b) and dir_a != dir_b
rendered_a = json.load(open(dir_a + "/rendered.argv.json", encoding="utf-8"))
rendered_b = json.load(open(dir_b + "/rendered.argv.json", encoding="utf-8"))
push_a = json.load(open(push_a_json, encoding="utf-8"))
push_b = json.load(open(push_b_json, encoding="utf-8"))
assert rendered_a["run_id"] == a_o["run_id"] and rendered_b["run_id"] == b_o["run_id"], "rendered status run_id mismatch"
assert rendered_a["run_id"] != rendered_b["run_id"], "rendered status collision across a/b"
assert rendered_a["bundle_sha256"] == push_a["bundle_sha256"], "a rendered bundle sha != push"
assert rendered_b["bundle_sha256"] == push_b["bundle_sha256"], "b rendered bundle sha != push"
assert rendered_a["env"]["LEM_TOKEN"] == "secret:demo_token", "rendered argv must carry secret reference only"
assert "lem-demo-value" not in json.dumps(rendered_a), "rendered argv leaked secret value"
assert push_a["config_rev"] != push_b["config_rev"], "a/b config_rev must differ"
assert push_a["definition_rev"] == push_b["definition_rev"] == unit_rev, (
    f"push definition_rev mismatch: a {push_a['definition_rev']} b {push_b['definition_rev']} unit {unit_rev}"
)

wal_a_dir, wal_b_dir = dir_a + "/wal", dir_b + "/wal"
assert os.path.isdir(wal_a_dir) and os.path.isdir(wal_b_dir) and wal_a_dir != wal_b_dir
wal_a_file = os.path.join(wal_a_dir, a_o["run_id"] + ".jsonl")
wal_b_file = os.path.join(wal_b_dir, b_o["run_id"] + ".jsonl")
assert os.path.isfile(wal_a_file) and os.path.isfile(wal_b_file), "per-bridge WAL file missing"
wal_a = [json.loads(l) for l in open(wal_a_file, encoding="utf-8") if l.strip()]
wal_b = [json.loads(l) for l in open(wal_b_file, encoding="utf-8") if l.strip()]
assert len(wal_a) == 24 and len(wal_b) == 400, (len(wal_a), len(wal_b))
assert all(r["engine_id"] == "qwen4-eval-a" and r["run_id"] == a_o["run_id"] for r in wal_a)
assert all(r["engine_id"] == "qwen4-eval-b" and r["run_id"] == b_o["run_id"] for r in wal_b)
assert [r["raw"] for r in wal_a] == [r["raw"] for r in a_recs]
assert [r["raw"] for r in wal_b] == [r["raw"] for r in b_recs]
wal_a_names = sorted(os.listdir(wal_a_dir))
wal_b_names = sorted(os.listdir(wal_b_dir))
assert wal_a_names and wal_b_names
assert all(n.startswith("qwen4-eval-a-") for n in wal_a_names), wal_a_names
assert all(n.startswith("qwen4-eval-b-") for n in wal_b_names), wal_b_names
assert not (set(wal_a_names) & set(wal_b_names)), "WAL file name collision across a/b"
assert os.path.isfile(dir_a + "/bundle.json") and os.path.isfile(dir_b + "/bundle.json")

# Separate store paths / index / run metadata for a and b.
assert os.path.isfile(f"{store}/bridges/qwen4-eval-a/desired.toml")
assert os.path.isfile(f"{store}/bridges/qwen4-eval-b/desired.toml")
assert f"{store}/bridges/qwen4-eval-a/history/runs/{a_o['run_id']}/meta.json" != (
    f"{store}/bridges/qwen4-eval-b/history/runs/{b_o['run_id']}/meta.json"
)

# §5.3: git tracks NO artifacts/ paths and NO raw-log jsonl; the only tracked .jsonl files
# are §5.1 history/index.jsonl run records (open/close metadata, never log records/raws).
tracked = subprocess.check_output(["git", "-C", store, "ls-files"]).decode().splitlines()
assert tracked, "store tracks no files"
assert not any(p.startswith("artifacts/") or "/artifacts/" in p for p in tracked), f"artifacts/ path tracked: {tracked}"
assert not any(p.startswith("bridge-state") or "/bridge-state/" in p or p.endswith(".gz") for p in tracked), tracked
jsonl_tracked = [p for p in tracked if p.endswith(".jsonl")]
assert jsonl_tracked, "history indexes must be tracked"
for p in jsonl_tracked:
    assert re.fullmatch(r"bridges/[a-z0-9._-]+/history/index\.jsonl", p), f"unexpected tracked .jsonl path: {p}"
    lines = [l for l in open(os.path.join(store, p), encoding="utf-8") if l.strip()]
    assert lines, f"empty tracked index {p}"
    assert all(len(l) < 2048 for l in lines), f"oversized tracked jsonl line (log blob?) in {p}"
    for l in lines:
        rec = json.loads(l)
        assert rec.get("kind") in ("open", "close"), f"non-run-record in tracked index {p}: {rec}"
        for forbidden in ("raw", "seq", "ts_source", "fields", "artifact_bytes"):
            assert forbidden not in rec, f"log-record field {forbidden} in tracked history {p}"
print(f"a/b multiplicity: a config_rev {a_o['config_rev'][:16]}… vs b {b_o['config_rev'][:16]}… differ; def_rev {a_o['definition_rev']} + model sha equal; artifacts 24 vs 400 records differ; separate bridge-state WAL/rendered dirs; {len(jsonl_tracked)} tracked .jsonl = only history/index.jsonl metadata")
EOF
then die "a/b multiplicity depth"; fi
ok "M0 §4.5 multiplicity + §5.3: qwen4-eval-b own open/close/engine_id/meta/trailers; config_rev differs from a, definition_rev+model sha equal both, artifact shas differ; separate bridge-state dirs/WALs/rendered status; git tracks no artifacts/ or raw-log jsonl (only history/index.jsonl)"

echo "== 5b. §4.4 secret values printed by the engine (stdout+stderr) are scrubbed by the bridge itself =="
PLANTED_SECRET='lem-planted-secret-probe-7f3a'
PLANTED_FILE_SECRET='lem-envfile-secret-probe-5d8a'
# Snapshot repo-root file CONTENT (sha256 digest, not mtime/size) outside runtime roots BEFORE
# the secret checks: anything created or content-modified under the engine's cwd (repo root)
# during the check is scanned for the planted secret afterwards; unchanged source files (which
# legitimately contain this literal in verify.sh) are not treated as leaks. Runtime roots are
# scanned in full except bridge-state/secrets.
ROOT_BEFORE="$WORK/root-before.sha256"
if ! find . -path ./.git -prune -o -path ./target -prune -o -path ./store -prune -o -path ./artifacts -prune -o -path ./bridge-state -prune -o -type f -exec sha256sum {} + | sort > "$ROOT_BEFORE"; then
  die "sha256 manifest of repo root file contents before secret check"
fi
if ! mkdir -p bridge-state/secrets; then die "mkdir bridge-state/secrets"; fi
if ! printf '%s' "$PLANTED_SECRET" > bridge-state/secrets/print_probe_key; then die "write secrets/print_probe_key"; fi
if ! chmod 400 bridge-state/secrets/print_probe_key; then die "chmod secrets/print_probe_key"; fi
# env_file source (§4.4): read-only 0600 file in the secrets root; comment line + one planted
# KEY=VALUE merged into the engine env. Its value is DISTINCT from the secret: value so the
# [redacted] assertion proves env_file-derived values independently enter the conservative
# scrub set (not merely because the same literal was already a secret).
if ! printf '# env_file probe comment (ignored)\nPRINT_EXTRA_ENV=%s\n' "$PLANTED_FILE_SECRET" > bridge-state/secrets/print_probe_env; then
  die "write secrets/print_probe_env"
fi
if ! chmod 600 bridge-state/secrets/print_probe_env; then die "chmod secrets/print_probe_env"; fi

# secret-print-f: known 4-line script exercising BOTH channels plus the env_file-merged key:
# stdout secret, stderr secret, env_file value, plain tail. Short sleeps keep stdout/stderr
# interleave deterministic and below heartbeat 3.0.
if ! $LEM bridge new --store store --bridge secret-print-f --definition strata --model none \
      --exe /bin/sh --cwd "$PWD" \
      --argv -c --argv 'echo "STDOUT_KEY=$API_KEY"; sleep 0.2; echo "STDERR_KEY=$API_KEY" 1>&2; sleep 0.2; echo "FILE_KEY=$PRINT_EXTRA_ENV"; sleep 0.2; echo "tail ok"' \
      --env API_KEY=secret:print_probe_key --env ENV_FILE_REF=env_file:print_probe_env --heartbeat 3.0 >/dev/null; then
  die "secret-print bridge new"
fi
if ! $LEM bridge push --store store --state bridge-state --bridge secret-print-f >/dev/null; then
  die "secret-print bridge push"
fi
if ! $LEM bridge run --store store --state bridge-state --artifacts artifacts \
      --bridge secret-print-f --online --reason "secret scrub probe" > "$WORK/run-secret.json"; then
  die "secret-print run"
fi
if ! ART_SP=$(run_artifact_sha "$WORK/run-secret.json"); then die "artifact_sha256 parse: secret-print"; fi
F_SP="artifacts/${ART_SP:0:2}/$ART_SP.jsonl"
test -f "$F_SP" || die "secret-print artifact missing"
[ "$(sha256sum "$F_SP" | awk '{print $1}')" = "$ART_SP" ] || die "secret-print artifact sha mismatch"

# secret-cap-h: max_line_bytes 66 (§4.4 floor: >= 64) cuts THROUGH a long line that contains
# the secret: 60 A's + `pre-<secret>-post`, secret starts at byte 64 so the cap bites 2 bytes
# into its original span. Scrub-before-cap must leave no secret prefix; the [truncated N bytes]
# marker stays and the cut may slice the [redacted] marker itself without leaking.
if ! $LEM bridge new --store store --bridge secret-cap-h --definition strata --model none \
      --exe /bin/sh --cwd "$PWD" --max-line 76 \
      --argv -c --argv 'printf "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAApre-%s-post\n" "$API_KEY"' \
      --env API_KEY=secret:print_probe_key --heartbeat 3.0 >/dev/null; then
  die "secret-cap bridge new"
fi
if ! $LEM bridge push --store store --state bridge-state --bridge secret-cap-h >/dev/null; then
  die "secret-cap bridge push"
fi
if ! $LEM bridge run --store store --state bridge-state --artifacts artifacts \
      --bridge secret-cap-h --online --reason "secret cap probe" > "$WORK/run-secret-cap.json"; then
  die "secret-cap run"
fi
if ! ART_SPC=$(run_artifact_sha "$WORK/run-secret-cap.json"); then die "artifact_sha256 parse: secret-cap"; fi
F_SPC="artifacts/${ART_SPC:0:2}/$ART_SPC.jsonl"
test -f "$F_SPC" || die "secret-cap artifact missing"
[ "$(sha256sum "$F_SPC" | awk '{print $1}')" = "$ART_SPC" ] || die "secret-cap artifact sha mismatch"

ROOT_AFTER="$WORK/root-after.sha256"
if ! find . -path ./.git -prune -o -path ./target -prune -o -path ./store -prune -o -path ./artifacts -prune -o -path ./bridge-state -prune -o -type f -exec sha256sum {} + | sort > "$ROOT_AFTER"; then
  die "sha256 manifest of repo root file contents after secret check"
fi
if ! python3 - "$PLANTED_SECRET" "$PLANTED_FILE_SECRET" "$WORK/run-secret.json" "$F_SP" \
    "$WORK/run-secret-cap.json" "$F_SPC" "$WORK" "$ROOT_BEFORE" "$ROOT_AFTER" <<'EOF'
import json, os, re, shutil, subprocess, sys
needle, file_needle, run_json, artifact, cap_json, cap_artifact, work, root_before, root_after = sys.argv[1:10]
needle_bytes = needle.encode()
prefix_bytes = needle[:12].encode()  # catches truncated/partial secret leaks too
file_needle_bytes = file_needle.encode()
file_prefix_bytes = file_needle[:12].encode()
def leaks(data):
    return (
        needle_bytes in data or prefix_bytes in data
        or file_needle_bytes in data or file_prefix_bytes in data
    )

run = json.load(open(run_json, encoding="utf-8"))
assert run["records"] == 4, f"secret-print run records = {run['records']}, expected exact 4"
recs = [json.loads(l) for l in open(artifact, encoding="utf-8") if l.strip()]
assert len(recs) == 4, f"secret-print artifact records = {len(recs)}, expected exact 4"
expected = [
    "STDOUT_KEY=[redacted]",
    "STDERR_KEY=[redacted]",
    "FILE_KEY=[redacted]",  # env_file-resolved value enters the conservative scrub set
    "tail ok",
]
assert [r["raw"] for r in recs] == expected, (
    f"stdout+stderr secret + env_file lines must be preserved in order and scrubbed: {[r['raw'] for r in recs]}"
)
assert "STDOUT_KEY=[redacted]" in recs[0]["raw"] and "STDERR_KEY=[redacted]" in recs[1]["raw"]
assert recs[2]["raw"] == "FILE_KEY=[redacted]"
blob = json.dumps(recs, ensure_ascii=False)
assert needle not in blob and file_needle not in blob, f"artifact record leaked planted secret/env_file value: {blob}"
wal = os.path.join(run["wal"], run["run_id"] + ".jsonl")
assert os.path.isfile(wal), f"secret-print WAL missing: {wal}"
wal_recs = [json.loads(l) for l in open(wal, encoding="utf-8") if l.strip()]
assert len(wal_recs) == 4, f"WAL records = {len(wal_recs)}, expected 4"
assert [r["raw"] for r in wal_recs] == expected, f"WAL raws differ from artifact: {[r['raw'] for r in wal_recs]}"
wal_txt = open(wal, encoding="utf-8", errors="replace").read()
assert not leaks(wal_txt.encode()), f"WAL leaked planted secret/env_file value/prefix: {wal_txt}"

cap_run = json.load(open(cap_json, encoding="utf-8"))
assert cap_run["records"] == 1, f"secret-cap run records = {cap_run['records']}, expected 1"
cap_recs = [json.loads(l) for l in open(cap_artifact, encoding="utf-8") if l.strip()]
assert len(cap_recs) == 1, f"secret-cap artifact records = {len(cap_recs)}"
raw = cap_recs[0]["raw"]
assert raw == "A" * 60 + "pre-[redacted]-p [truncated 3 bytes]", f"cap-truncated raw: {raw!r}"
# cap 76 slices the RAW secret span at exactly 12 bytes while the [redacted] marker survives
# intact — pins scrub-before-cap end to end.
assert "[truncated 3 bytes]" in raw and needle not in raw, f"markers missing: {raw!r}"
assert needle[:12] not in raw and needle not in raw, f"secret prefix leaked through cap: {raw!r}"
assert cap_recs[0]["fields"].get("truncated") is True, cap_recs[0]
cap_wal = os.path.join(cap_run["wal"], cap_run["run_id"] + ".jsonl")
assert os.path.isfile(cap_wal), f"secret-cap WAL missing: {cap_wal}"
cap_wal_recs = [json.loads(l) for l in open(cap_wal, encoding="utf-8") if l.strip()]
assert len(cap_wal_recs) == 1 and cap_wal_recs[0]["raw"] == raw, cap_wal_recs

def parse_manifest(path):
    out = {}
    for line in open(path, encoding="utf-8"):
        line = line.rstrip("\n")
        if not line:
            continue
        parts = line.split("  ", 1)
        assert len(parts) == 2, f"bad root sha256 manifest line: {line!r}"
        digest, rel = parts
        assert re.fullmatch(r"[0-9a-f]{64}", digest), f"bad sha256 digest in root manifest: {line!r}"
        out[rel] = digest
    return out

before = parse_manifest(root_before)
after = parse_manifest(root_after)
assert before, "root-before content manifest is empty"
assert after, "root-after content manifest is empty"
changed_root = sorted(p for p, digest in after.items() if before.get(p) != digest)

# Fail-closed scan: collect every read/walk error instead of skipping files.
errors = []
hits = []
secrets_dir = os.path.abspath(os.path.join("bridge-state", "secrets"))
roots = ["store", "artifacts", "bridge-state", work]

def scan_bytes(p):
    try:
        data = open(p, "rb").read()
    except OSError as e:
        errors.append(f"unreadable {p}: {e}")
        return
    if leaks(data):
        hits.append(p)

def on_walk_error(e):
    errors.append(f"walk error: {e}")

for root in roots:
    if os.path.islink(root):
        errors.append(f"scan root is a symlink (fail-closed): {root}")
    if not os.path.exists(root):
        errors.append(f"missing scan root: {root}")
        continue
    for dirpath, dirnames, filenames in os.walk(root, topdown=True, onerror=on_walk_error, followlinks=False):
        da = os.path.abspath(dirpath)
        if da == secrets_dir or da.startswith(secrets_dir + os.sep):
            dirnames[:] = []
            continue
        # Fail-closed: scanned roots must contain no symlinks (nothing is followed or skipped).
        for name in list(dirnames) + list(filenames):
            entry = os.path.join(dirpath, name)
            if os.path.islink(entry):
                errors.append(f"symlink under scanned root (fail-closed): {entry}")
        for fn in filenames:
            p = os.path.join(dirpath, fn)
            if os.path.islink(p):
                continue
            scan_bytes(p)

# Repo-root/cwd files created or modified during the check (engine cwd == repo root).
for p in changed_root:
    scan_bytes(p)

assert not errors, f"leak scan failed closed on read/walk errors: {errors[:5]} (total {len(errors)})"
assert not hits, f"planted secret/env_file value (or its 12-char prefix) leaked into state/root/work files: {hits}"

def scan_git_history(repo):
    g = subprocess.run(["git", "-C", repo, "log", "-p", "--all"], capture_output=True)
    assert g.returncode == 0, f"git log -p --all scan failed rc={g.returncode} in {repo}: {g.stderr[:300]!r}"
    return g.stdout

# Scan git history text of the REAL acceptance store: `git log -p --all` renders every commit's
# textual diff, so compressed objects cannot hide the literal.
real_head_before = subprocess.check_output(["git", "-C", "store", "rev-parse", "HEAD"]).decode().strip()
real_hist = scan_git_history("store")
assert not leaks(real_hist), (
    "planted secret/env_file literal/prefix appears in git history (git log -p --all)"
)

# Active negative control: prove the history guard actually bites when the secret DID enter git
# history. Non-destructive by construction: operate only on a COPY of ./store under $WORK,
# commit the planted file via raw git, then git revert it (history retains the original commit),
# assert `git log -p --all` DETECTS the secret, then delete the copy; the real acceptance store is
# never mutated (HEAD/status/history asserted unchanged afterwards).
ctrl = os.path.join(work, "leak-history-control")
assert not os.path.exists(ctrl), f"control copy path already exists: {ctrl}"
shutil.copytree("store", ctrl)
probe_rel = "leak-probe-negative-control.txt"
with open(os.path.join(ctrl, probe_rel), "wb") as fh:
    fh.write(needle_bytes + b"\n" + file_needle_bytes + b"\n")

def ctrl_git(args):
    r = subprocess.run(["git", "-C", ctrl] + args, capture_output=True)
    assert r.returncode == 0, f"control-store git {args} failed rc={r.returncode}: {r.stderr[:300]!r}"
    return r.stdout

ctrl_git(["add", "--", probe_rel])
ctrl_git(["commit", "-m", "negative control: planted secret enters history"])
ctrl_git(["revert", "--no-edit", "HEAD"])
assert not os.path.exists(os.path.join(ctrl, probe_rel)), "control revert did not remove planted file"
assert ctrl_git(["status", "--porcelain"]).decode().strip() == "", "control store dirty after revert"
ctrl_hist = scan_git_history(ctrl)
assert needle_bytes in ctrl_hist and prefix_bytes in ctrl_hist and file_needle_bytes in ctrl_hist and file_prefix_bytes in ctrl_hist, (
    "negative control FAILED: git log -p --all did NOT detect the planted secret/env_file value after "
    "commit+revert; the history guard would be vacuous"
)
shutil.rmtree(ctrl)
real_head_after = subprocess.check_output(["git", "-C", "store", "rev-parse", "HEAD"]).decode().strip()
assert real_head_after == real_head_before, (
    f"real acceptance store HEAD changed by negative control: {real_head_before} -> {real_head_after}"
)
assert subprocess.check_output(["git", "-C", "store", "status", "--porcelain"]).decode().strip() == "", (
    "real acceptance store dirty after negative control"
)
real_hist_after = scan_git_history("store")
assert not leaks(real_hist_after), (
    "real acceptance store history polluted by negative control"
)
print(
    f"secret scrub: stdout+stderr+env_file bridge {len(recs)} records == {expected} "
    f"(env_file value independently [redacted], plain tail intact); cap bridge 1 record raw {raw!r} "
    f"(no secret prefix, markers intact); 0 leaks of secret OR env_file value in store/ artifacts/ bridge-state/ + {len(changed_root)} content-changed root files "
    f"(sha256 manifest compare) + work; 0 symlinks under scanned roots; "
    f"git log -p --all clean on real store (HEAD {real_head_before[:16]} unchanged); "
    f"negative control on WORK store copy DETECTED planted secret+env_file value after commit+revert (copy deleted); "
    f"read/walk errors 0"
)
EOF
then die "secret-scrub leak guard"; fi
ok "M0 §4.4: engine-printed secret scrubbed from BOTH stdout+stderr to [redacted] AND env_file-resolved value independently to [redacted] — exact 4 records, raws preserved in order; max_line_bytes cut-through-secret leaks no prefix and keeps markers; content-hash (sha256) root manifest, symlink fail-closed scan, active git log -p --all negative control on WORK store copy (real store pristine/HEAD unchanged) find 0 leaks of secret/env_file value in store/ artifacts/ bridge-state/ root/work"

echo "== 6. kill the server: bridge boots from the persisted bundle alone (§17.4) =="
wal_dir="bridge-state/bridges/qwen4-eval-a/wal"
if ! wal_before=$(find "$wal_dir" -maxdepth 1 -type f -name '*.jsonl' | wc -l); then
  die "count WAL files before offline drill"
fi
[ "$wal_before" -ge 1 ] || die "no online WAL entry before offline drill"
if ! head_store=$(git -C store rev-parse HEAD); then die "rev-parse HEAD before offline drill"; fi
if ! mv store store.hidden; then die "hide store -> store.hidden for offline drill"; fi
if ! $LEM bridge run --state bridge-state --bridge qwen4-eval-a > "$WORK/run-a-offline.json"; then
  if ! mv store.hidden store 2>/dev/null; then
    cat "$WORK/run-a-offline.json" >&2 || true
    die "offline bridge run failed; store.hidden restore failed (trap retries)"
  fi
  die "offline bridge run failed (store restored)"
fi
if ! mv store.hidden store; then die "restore store.hidden -> store after offline drill"; fi
if ! head_after=$(git -C store rev-parse HEAD); then die "rev-parse HEAD after offline drill"; fi
[ "$head_store" = "$head_after" ] || die "offline run touched git history"
if ! wal_after=$(find "$wal_dir" -maxdepth 1 -type f -name '*.jsonl' | wc -l); then
  die "count WAL files after offline drill"
fi
[ "$wal_after" -eq "$((wal_before + 1))" ] || die "WAL did not grow by one offline run ($wal_before -> $wal_after)"
if ! python3 - "$WORK/run-a-online.json" "$WORK/run-a-offline.json" \
    "$WORK/push-qwen4-eval-a.json" bridge-state/bridges/qwen4-eval-a "$F_A" <<'EOF'
import json, os, sys
online_json, offline_json, push_json, state_dir, F_A = sys.argv[1:6]
online = json.load(open(online_json, encoding="utf-8"))
offline = json.load(open(offline_json, encoding="utf-8"))
push = json.load(open(push_json, encoding="utf-8"))
assert online["online"] is True and offline["online"] is False
assert online["bridge"] == offline["bridge"] == "qwen4-eval-a"

online_artifact_lines = sum(1 for l in open(F_A, encoding="utf-8") if l.strip())
assert online["records"] == online_artifact_lines, f"online records {online['records']} != artifact lines {online_artifact_lines}"
assert offline["records"] == online["records"], (
    f"offline records {offline['records']} != online records {online['records']} (derived from artifact)"
)
assert offline["exit_code"] == 0 and offline["crash_class"] == "ok", offline

# Bundle hash in bridge-state equals the pushed bundle's sha (push output == run outputs == rendered.argv).
pushed_sha = push["bundle_sha256"]
assert online["bundle_sha256"] == pushed_sha, "online run bundle sha != push sha"
assert offline["bundle_sha256"] == pushed_sha, "offline run bundle sha != push sha"
rendered = json.load(open(os.path.join(state_dir, "rendered.argv.json"), encoding="utf-8"))
assert rendered["bundle_sha256"] == pushed_sha, "rendered.argv bundle_sha256 != push sha"
assert rendered["run_id"] == offline["run_id"], "rendered.argv run_id not the offline run"

# New WAL file matches the online artifact raws line-for-line.
wal_file = os.path.join(offline["wal"], offline["run_id"] + ".jsonl")
assert os.path.isfile(wal_file), f"new WAL file missing: {wal_file}"
wal_recs = [json.loads(l) for l in open(wal_file, encoding="utf-8") if l.strip()]
art_recs = [json.loads(l) for l in open(F_A, encoding="utf-8") if l.strip()]
assert len(wal_recs) == offline["records"], f"WAL records {len(wal_recs)} != offline records {offline['records']}"
assert [r["raw"] for r in wal_recs] == [r["raw"] for r in art_recs], "offline WAL raws differ from online artifact"
assert [r["seq"] for r in wal_recs] == [r["seq"] for r in art_recs], "offline WAL seqs differ from online artifact"
assert [r["kind"] for r in wal_recs] == [r["kind"] for r in art_recs], "offline WAL kinds differ from online artifact"
assert wal_recs[0]["run_id"] == offline["run_id"] and art_recs[0]["run_id"] == online["run_id"]
assert all(r["engine_id"] == "qwen4-eval-a" for r in wal_recs + art_recs)
assert all(r["config_rev"] == art_recs[0]["config_rev"] for r in wal_recs)
assert all(r["definition_rev"] == art_recs[0]["definition_rev"] for r in wal_recs)
print(f"offline drill: records {offline['records']} == online {online['records']} (artifact lines {online_artifact_lines}); {len(wal_recs)} WAL raws line-for-line; bundle sha {pushed_sha[:16]}… matches push")
EOF
then die "offline drill assertions"; fi
ok "server offline: engine ran from cached bundle, records/raws match online line-for-line, WAL grew, bundle sha matches push, git untouched"

echo "== 7. two doors, one registry (§17.7): CLI vs tools.json vs MCP =="
if ! $LEM tools list --json > "$WORK/cli-tools.json"; then die "lem tools list --json failed"; fi
if ! diff -u "$WORK/cli-tools.json" store/interface/tools.json >/dev/null; then
  die "CLI tools list --json vs store/interface/tools.json differ"
fi
if ! git -C store show HEAD:interface/tools.json > "$WORK/head-tools.json"; then
  die "git show HEAD:interface/tools.json failed"
fi
if ! diff -u "$WORK/head-tools.json" "$WORK/cli-tools.json" >/dev/null; then
  die "committed HEAD:interface/tools.json vs CLI tools list --json differ"
fi
mcp_call() {
  local req="$1" outfile="$2"
  if ! printf '%s\n' "$req" | $LEM mcp --store store --artifacts artifacts > "$WORK/$outfile"; then
    die "MCP call $outfile failed: $req"
  fi
}
mcp_call '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' mcp-list.json
if ! python3 - "$WORK/cli-tools.json" "$WORK/mcp-list.json" <<'EOF'
import json, sys
cli_path, mcp_path = sys.argv[1:3]
cli = json.load(open(cli_path, encoding="utf-8"))
assert isinstance(cli, list) and cli, "tools list --json must be a non-empty array"
cli_keys = {
    "name", "description", "input_schema", "output_schema",
    "mutating", "cost_class", "requires_role", "example",
}
# Build the expected MCP payload from the CLI array with ONLY input_schema -> inputSchema.
expected = []
for rec in cli:
    assert isinstance(rec, dict), rec
    assert set(rec.keys()) == cli_keys, f"CLI tool record keys: {sorted(rec.keys())}"
    renamed = {"inputSchema" if k == "input_schema" else k: v for k, v in rec.items()}
    assert "input_schema" not in renamed and "inputSchema" in renamed
    expected.append(renamed)

resp = json.load(open(mcp_path, encoding="utf-8"))
assert resp["jsonrpc"] == "2.0" and resp["id"] == 1, resp
assert isinstance(resp.get("result"), dict), resp
mcp = resp["result"]["tools"]
assert isinstance(mcp, list), type(mcp)
assert len(mcp) == len(expected) == len(cli), (len(mcp), len(expected), len(cli))
mcp_keys = (cli_keys - {"input_schema"}) | {"inputSchema"}
for t in mcp:
    assert isinstance(t, dict), t
    assert set(t.keys()) == mcp_keys, f"MCP tool record keys: {sorted(t.keys())}"
for m, e in zip(mcp, expected):
    assert m == e, f"MCP tool record != CLI record re-keyed: {m} vs {e}"
# Canonical byte compare: identical values/keys/array order, MCP = CLI array re-keyed only.
mcp_json = json.dumps(mcp, sort_keys=True, ensure_ascii=False)
exp_json = json.dumps(expected, sort_keys=True, ensure_ascii=False)
assert mcp_json.encode("utf-8") == exp_json.encode("utf-8"), (
    "MCP tools/list tools array is not byte-identical to the CLI array re-keyed "
    f"input_schema->inputSchema:\nMCP: {mcp_json}\nEXPECTED: {exp_json}"
)
print(f"door identity: MCP tools/list tools array == CLI tools list array with ONLY input_schema→inputSchema re-keyed ({len(mcp)} tools, all 8 ToolRecord fields; canonical JSON byte-equal)")
EOF
then die "MCP vs CLI normalized-key payload identity"; fi
ok "M0 §12.5 exit #3 normalized-key identity: tools.json == committed HEAD == CLI tools list (byte-identical); MCP tools/list payload == CLI array with ONLY input_schema→inputSchema re-keyed (canonical-JSON byte-equal, all 8 ToolRecord fields per tool)"

if ! $LEM logs search --store store --artifacts artifacts --bridge qwen4-eval-a \
      --query "out of memory" --json > "$WORK/cli-logs.json"; then
  die "CLI logs search failed"
fi
mcp_call '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"logs.search","arguments":{"bridge":"qwen4-eval-a","query":"out of memory"}}}' mcp-logs.json
if ! python3 - "$WORK/cli-logs.json" "$WORK/mcp-logs.json" <<'EOF'
import json, sys
cli = json.load(open(sys.argv[1], encoding="utf-8"))
resp = json.load(open(sys.argv[2], encoding="utf-8"))
assert resp["jsonrpc"] == "2.0" and resp["id"] == 2, resp
assert resp["result"]["isError"] is False, resp
mcp = json.loads(resp["result"]["content"][0]["text"])
assert isinstance(cli, list) and isinstance(mcp, list)
assert cli, "CLI logs.search answer is empty"
assert mcp, "MCP logs.search answer is empty"
assert cli == mcp, "CLI and MCP logs.search answers differ record-for-record"
hits = [r for r in cli if isinstance(r, dict) and "out of memory" in str(r.get("raw", ""))]
assert hits, f"no hit raw contains 'out of memory': {cli}"
assert all("seq" in r for r in hits), f"hit missing seq: {hits}"
assert any(r.get("event") == "oom" and r.get("level") == "error" for r in hits), hits
assert [r.get("seq") for r in cli] == [r.get("seq") for r in mcp], "seq order differs between doors"
assert all(r.get("seq") is not None for r in cli), "records carry no seq"
assert cli[0]["run_id_search"].startswith("qwen4-eval-a-")
print("logs.search: hits", len(cli), "seqs", [r["seq"] for r in cli], "raw", hits[0]["raw"][:60])
EOF
then die "two-door logs.search identity/concrete content"; fi
ok "M0: logs.search both doors non-empty — 'out of memory' hit raw+seq+oom, answers identical record-for-record"

if ! $LEM engines list --store store --json > "$WORK/cli-engines.json"; then die "CLI engines list failed"; fi
mcp_call '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"engines.list","arguments":{}}}' mcp-engines.json
if ! $LEM config get --store store --bridge qwen4-eval-a --json > "$WORK/cli-config.json"; then die "CLI config get failed"; fi
mcp_call '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"config.get","arguments":{"bridge":"qwen4-eval-a"}}}' mcp-config.json
# one MCP error-path call (bad_args): isError must be true and payload is the error record shape.
mcp_call '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"logs.search","arguments":{"bridge":"qwen4-eval-a"}}}' mcp-err.json
if ! python3 - "$WORK" store/bridges/qwen4-eval-a/desired.toml <<'EOF'
import hashlib, json, sys
work, desired_path = sys.argv[1], sys.argv[2]
desired_rev = hashlib.sha256(open(desired_path, "rb").read()).hexdigest()[:16]

cli_e = json.load(open(work + "/cli-engines.json", encoding="utf-8"))
resp_e = json.load(open(work + "/mcp-engines.json", encoding="utf-8"))
assert resp_e["id"] == 3 and resp_e["result"]["isError"] is False, resp_e
mcp_e = json.loads(resp_e["result"]["content"][0]["text"])
assert cli_e == mcp_e, "engines.list differs between CLI and MCP doors"
assert isinstance(cli_e, list) and cli_e, cli_e
for e in cli_e:
    assert set(e.keys()) == {"bridge", "config_rev", "last_index_entry"}, e.keys()
names = [e["bridge"] for e in cli_e]
assert names == sorted(names), f"engines.list order not deterministic: {names}"
for want in ("qwen4-eval-a", "qwen4-eval-b", "gap-c", "trap-d", "silent-d", "smoke-ok-1"):
    assert want in names, f"bridge {want} missing from engines.list: {names}"
ea = next(e for e in cli_e if e["bridge"] == "qwen4-eval-a")
assert ea["config_rev"] == desired_rev, f"engines.list config_rev {ea['config_rev']} != {desired_rev}"
assert ea["last_index_entry"]["kind"] == "close" and ea["last_index_entry"]["run_id"].startswith("qwen4-eval-a-")

cli_c = json.load(open(work + "/cli-config.json", encoding="utf-8"))
resp_c = json.load(open(work + "/mcp-config.json", encoding="utf-8"))
assert resp_c["id"] == 4 and resp_c["result"]["isError"] is False, resp_c
mcp_c = json.loads(resp_c["result"]["content"][0]["text"])
assert cli_c == mcp_c, "config.get differs between CLI and MCP doors"
assert cli_c["bridge"] == "qwen4-eval-a"
assert cli_c["revision"] == desired_rev, f"config.get revision {cli_c['revision']} != {desired_rev}"
assert cli_c["desired_toml"] == open(desired_path, encoding="utf-8").read()

resp_err = json.load(open(work + "/mcp-err.json", encoding="utf-8"))
assert resp_err["id"] == 5 and resp_err["result"]["isError"] is True, resp_err
err = json.loads(resp_err["result"]["content"][0]["text"])
assert err["code"] == "bad_args", err
assert "bridge and query" in err["message"], err
assert err["hint"], err
print(f"engines.list parity ({len(cli_e)} bridges), config.get parity (rev {desired_rev}), MCP error isError=true code={err['code']}")
EOF
then die "engines/config two-door parity + MCP error path"; fi
ok "M0: engines.list + config.get identical CLI↔MCP; MCP error path isError:true with documented error record"

echo "== 7b. §12.5 CLI error door E2E: ghost bridge → exit 3 + one top-level error record + ≤1 stderr line =="
CFG_RC=0
$LEM config get --store store --bridge ghost --json >"$WORK/err-config.json" 2>"$WORK/err-config.stderr" || CFG_RC=$?
LOGS_RC=0
$LEM logs search --bridge ghost --query x --json >"$WORK/err-logs.json" 2>"$WORK/err-logs.stderr" || LOGS_RC=$?
if ! python3 - "$CFG_RC" "$WORK/err-config.json" "$WORK/err-config.stderr" "$LOGS_RC" "$WORK/err-logs.json" "$WORK/err-logs.stderr" <<'EOF'
import json, sys
cfg_rc, cfg_out, cfg_err, logs_rc, logs_out, logs_err = sys.argv[1:7]

def check(label, rc_text, out_path, err_path):
    rc = int(rc_text)
    assert rc == 3, f"{label}: exit code {rc}, expected 3 (no_such_bridge precondition §12.5)"
    text = open(out_path, encoding="utf-8").read()
    # Entire stdout must be exactly one JSON document: json.loads on the whole stream rejects
    # prose/NDJSON/trailing garbage.
    rec = json.loads(text)
    assert isinstance(rec, dict), f"{label}: stdout must be one JSON object: {text[:200]}"
    assert set(rec.keys()) == {"ok", "error"}, f"{label}: top-level keys {sorted(rec.keys())}; must be ok+error only"
    assert rec["ok"] is False, rec
    err = rec["error"]
    assert isinstance(err, dict), err
    assert set(err.keys()) == {"code", "message", "hint"}, f"{label}: error keys {sorted(err.keys())}"
    assert err["code"] == "no_such_bridge", f"{label}: error code {err['code']!r}"
    assert "ghost" in err["message"], f"{label}: message must name ghost: {err['message']!r}"
    assert isinstance(err["hint"], str) and err["hint"], f"{label}: hint missing"
    assert "result" not in rec, f"{label}: error record must not carry a result key"
    err_lines = [l for l in open(err_path, encoding="utf-8").read().splitlines() if l.strip()]
    assert len(err_lines) <= 1, f"{label}: stderr must carry ≤1 human line, got {len(err_lines)}: {err_lines}"
    assert all("lem: usage" not in l for l in err_lines), f"{label}: duplicate usage line: {err_lines}"
    print(f"{label}: rc=3, stdout one top-level error record code=no_such_bridge (no result), stderr lines {len(err_lines)}")

check("config get ghost", cfg_rc, cfg_out, cfg_err)
check("logs search ghost", logs_rc, logs_out, logs_err)
EOF
then die "CLI error-door E2E (config.get/logs.search ghost)"; fi
ok "M0 §12.5 CLI error door E2E: config get + logs search ghost bridge → rc 3, stdout exactly one top-level {ok:false,error:{code:no_such_bridge,message,hint}}, no result key, stderr ≤1 human line, no duplicate usage"

echo "== 8. rollback drill: git revert extract-rule commit, re-run, behavior restored (§5) =="
if ! pre_revert_count=$(git -C store rev-list --count HEAD); then die "commit count before revert"; fi
if ! pre_revert_heads=$(git -C store rev-list HEAD); then die "commit list before revert"; fi
if ! pre_revert_head=$(git -C store rev-parse HEAD); then die "rev-parse HEAD before revert"; fi
# §5.1 rollback primitive: no history rewrite — raw `git revert` IS the sanctioned rollback
# primitive. Its commit message is git-generated (`Revert "extract: append rule to strata"` +
# `This reverts commit …`) and therefore carries NO Lem-* trailers; that is a documented,
# explicit trailer exemption until P6/P8 `config.revert` replaces it (tracked there). Do not
# "fix" the revert commit with raw git trailers here.
if ! git -C store revert --no-edit "$EXTRACT_COMMIT" > "$WORK/revert.log" 2>&1; then
  cat "$WORK/revert.log" >&2 || true
  die "git revert extract-rule commit failed"
fi
if ! post_revert_count=$(git -C store rev-list --count HEAD); then die "commit count after revert"; fi
[ "$post_revert_count" -eq "$((pre_revert_count + 1))" ] || die "revert did not add exactly one commit"
if ! post_revert_head=$(git -C store rev-parse HEAD); then die "rev-parse HEAD after revert"; fi
if ! revert_parent=$(git -C store rev-parse "HEAD^"); then die "revert commit parent rev-parse"; fi
[ "$revert_parent" = "$pre_revert_head" ] || die "revert commit parent $revert_parent != pre-revert HEAD $pre_revert_head"
if ! git -C store merge-base --is-ancestor "$EXTRACT_COMMIT" HEAD; then
  die "original extract commit is no longer in history (rewrite)"
fi
for sha in $pre_revert_heads; do
  if ! git -C store merge-base --is-ancestor "$sha" HEAD; then die "history rewrite: $sha no longer an ancestor"; fi
done
if ! git -C store log --format=%s > "$WORK/store-subjects.txt"; then die "git log subjects dump"; fi
if ! grep -Fxq 'extract: append rule to strata' "$WORK/store-subjects.txt"; then
  die "original extract commit subject vanished from history"
fi
if ! store_status=$(git -C store status --porcelain); then die "git status failed after revert"; fi
if [ -n "$store_status" ]; then die "revert left dirty store state: $store_status"; fi
if ! python3 - store <<'EOF'
import re, subprocess, sys
store = sys.argv[1]
def_txt = open(store + "/definitions/strata/definition.toml", encoding="utf-8").read()
id_block = def_txt.split("[id]", 1)[1]
m = re.search(r"^version\s*=\s*(\d+)\s*$", id_block, re.M)
assert m and int(m.group(1)) == 1, f"definition display version after revert should be 1: {def_txt[:120]}"
ext_txt = open(store + "/definitions/strata/extract.toml", encoding="utf-8").read()
assert not any(line.strip() == "[error.oom]" for line in ext_txt.splitlines()), "error.oom table still present after revert"
files = subprocess.check_output(["git", "-C", store, "show", "--name-only", "--format=", "HEAD"]).decode().split()
assert set(files) == {"definitions/strata/definition.toml", "definitions/strata/extract.toml"}, files
subj = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s", "HEAD"]).decode().strip()
assert subj == 'Revert "extract: append rule to strata"', subj
print("revert commit:", subj, "| files:", sorted(files), "| definition display version 1, error.oom table gone")
EOF
then die "rollback definition/change-set state"; fi
if ! $LEM bridge push --store store --state bridge-state --bridge qwen4-eval-a > "$WORK/push-a-revert.json"; then
  die "re-push after revert"
fi
if ! $LEM bridge run --store store --state bridge-state --artifacts artifacts --bridge qwen4-eval-a \
      --online --reason "rollback re-run" > "$WORK/run-a-revert.json"; then
  die "rollback re-run failed"
fi
if ! ART_R=$(run_artifact_sha "$WORK/run-a-revert.json"); then die "artifact_sha256 parse: rollback"; fi
F_R="artifacts/${ART_R:0:2}/$ART_R.jsonl"
test -f "$F_R" || die "rollback artifact missing"
[ "$(sha256sum "$F_R" | awk '{print $1}')" = "$ART_R" ] || die "rollback artifact sha mismatch"
[ "$ART_R" != "$ART_A" ] || die "rollback artifact did not change (oom rule still active)"
if ! python3 - "$ART_A" "$F_A" "$ART_R" "$F_R" store \
    "$WORK/push-a-revert.json" "$WORK/run-a-revert.json" "$WORK/push-qwen4-eval-a.json" \
    "$EXTRACT_COMMIT" <<'EOF'
import hashlib, json, os, subprocess, sys
art_a, f_a, art_r, f_r, store, push_r, run_r, push_orig, extract_commit = sys.argv[1:10]
orig_recs = [json.loads(l) for l in open(f_a, encoding="utf-8") if l.strip()]
assert any(r.get("event") == "oom" for r in orig_recs), "original artifact must carry the oom event"
recs = [json.loads(l) for l in open(f_r, encoding="utf-8") if l.strip()]
assert len(recs) == len(orig_recs), f"re-run records {len(recs)} != original {len(orig_recs)}"
assert not any(r.get("event") == "oom" for r in recs), (
    f"oom event survived the revert: {[r for r in recs if r.get('event') == 'oom']}"
)
oom_line = [r for r in recs if "out of memory" in r.get("raw", "")]
assert oom_line, "out-of-memory raw line disappeared (raw bytes are never rewritten)"
assert all(r["level"] == "info" and r.get("event") != "oom" for r in oom_line), oom_line
assert oom_line[0]["ts_source"] == "ingest", oom_line[0]
assert all(r["config_rev"] == oom_line[0]["config_rev"] for r in recs)
# P2/T1 canonical definition_rev: sha256(definition.toml bytes ++ extract.toml bytes)[:16].
# Unit files after revert (worktree = revert commit) must hash back to the ORIGINAL seed hash;
# the edited extract-rule commit's unit files hash to a different revision (so the probe bites).
orig_def = open(store + "/definitions/strata/definition.toml", "rb").read()
orig_ext = open(store + "/definitions/strata/extract.toml", "rb").read()
orig_rev = hashlib.sha256(orig_def + orig_ext).hexdigest()[:16]
pre_def = subprocess.check_output(
    ["git", "-C", store, "show", f"{extract_commit}:definitions/strata/definition.toml"]
)
pre_ext = subprocess.check_output(
    ["git", "-C", store, "show", f"{extract_commit}:definitions/strata/extract.toml"]
)
pre_rev = hashlib.sha256(pre_def + pre_ext).hexdigest()[:16]
assert len(orig_rev) == 16 and len(pre_rev) == 16
assert pre_rev != orig_rev, "the extract edit must change the unit hash before revert"
seed_commit = subprocess.check_output(
    ["git", "-C", store, "log", "--reverse", "--format=%H"]
).decode().splitlines()[0]
seed_def = subprocess.check_output(
    ["git", "-C", store, "show", f"{seed_commit}:definitions/strata/definition.toml"]
)
seed_ext = subprocess.check_output(
    ["git", "-C", store, "show", f"{seed_commit}:definitions/strata/extract.toml"]
)
seed_rev = hashlib.sha256(seed_def + seed_ext).hexdigest()[:16]
assert orig_rev == seed_rev, (
    f"definition_rev after revert must RETURN to the original seed unit hash: {orig_rev} != {seed_rev}"
)
assert orig_recs[0]["definition_rev"] == pre_rev, "original run artifact must carry the edited unit hash"
assert all(r["definition_rev"] == orig_rev for r in recs), "re-run records must carry reverted definition_rev (unit hash16)"
assert all(isinstance(r["definition_rev"], str) for r in recs)

desired_path = store + "/bridges/qwen4-eval-a/desired.toml"
desired_rev = hashlib.sha256(open(desired_path, "rb").read()).hexdigest()[:16]
push_o = json.load(open(push_orig, encoding="utf-8"))
push_n = json.load(open(push_r, encoding="utf-8"))
run_n = json.load(open(run_r, encoding="utf-8"))
assert push_o["definition_rev"] == pre_rev, push_o
assert push_n["definition_rev"] == orig_rev, push_n
assert push_o["config_rev"] == desired_rev == push_n["config_rev"], "desired config revision changed unexpectedly"
assert run_n["bundle_sha256"] == push_n["bundle_sha256"], "re-run bundle sha != re-pushed bundle sha"
assert push_n["bundle_sha256"] != push_o["bundle_sha256"], "bundle sha unchanged after rule revert"
assert run_n["records"] == len(recs)

bundle = json.load(open("bridge-state/bridges/qwen4-eval-a/bundle.json", encoding="utf-8"))
# round-2 W6: an EXTERNAL reader must verify the self-hash envelope — the flatten design is
# worthless if only load_bundle ever checks it.
assert bundle["schema_version"] == 1, bundle.get("schema_version")
assert bundle["sha256"] == push_n["bundle_sha256"], "envelope sha != pushed bundle_sha256"
assert bundle["definition_rev"] == orig_rev, bundle["definition_rev"]
assert not any(line.strip() == "[error.oom]" for line in bundle["extraction_spec"].splitlines()), (
    "bundled extraction spec still carries [error.oom]"
)

idx = [json.loads(l) for l in open(store + "/bridges/qwen4-eval-a/history/index.jsonl", encoding="utf-8") if l.strip()]
opens = [l for l in idx if l["kind"] == "open"]
closes = [l for l in idx if l["kind"] == "close"]
assert len(opens) == 2 and len(closes) == 2, f"opens {len(opens)} closes {len(closes)}"
assert [o["definition_rev"] for o in opens] == [pre_rev, orig_rev], opens
assert all(o["config_rev"] == desired_rev for o in opens), "config_rev changed across revert"
assert closes[0]["artifact_sha256"] == art_a and closes[1]["artifact_sha256"] == art_r
assert closes[0]["records"] == len(orig_recs) and closes[1]["records"] == len(recs)
assert closes[1]["run_id"] == run_n["run_id"], (closes[1]["run_id"], run_n["run_id"])
# original artifact + original run record survive in the content-addressed store
assert os.path.isfile(f_a) and hashlib.sha256(open(f_a, "rb").read()).hexdigest() == art_a
assert any(c["artifact_sha256"] == art_a for c in closes), "original run record lost from index"
print(f"rollback re-run: {len(recs)} records, oom gone, definition_rev changed {pre_rev[:16]}… -> returned to seed unit hash {orig_rev[:16]}…, bundle sha {push_n['bundle_sha256'][:16]}… (was {push_o['bundle_sha256'][:16]}…), old artifact {art_a[:16]}… kept")
EOF
then die "rollback re-run behavior assertions"; fi
ok "rollback drill (§5.1-sanctioned raw git revert; git-generated subject, documented trailer exemption until P6/P8 config.revert): revert removes oom rule — re-run artifact has no oom event (level=info), definition_rev (unit hash16) CHANGED pre/post edit and RETURNED to the original seed hash after revert, change set consistent, original commits/artifacts preserved"

# §11 purity gate (hard gate, not a counted check): no engine names anywhere in crates/.
# Fail-closed grep: rc 1 (no match) passes; rc 0 (match) dies; rc >= 2 (scan error) dies.
grep_no_match "engine name in crates/ (§11 purity gate)" crates/ 'strata|qwen|llama|vllm|sglang|ollama|unsloth|iq4' -i -E

# dependency audit: run it when cargo-deny exists, never fake a pass when it does not; the
# SKIP disclosure is repeated in the final summary count line.
DENY_SUMMARY=""
if cargo deny --version >/dev/null 2>&1; then
    if ! cargo deny check; then die "cargo-deny check failed"; fi
    DENY_SUMMARY="cargo-deny check green"
else
    echo "SKIP cargo-deny (not installed)"
    DENY_SUMMARY="cargo-deny SKIPPED (not installed)"
fi

echo
echo "ALL $pass CHECKS PASSED (cargo-deny: $DENY_SUMMARY)"
