#!/usr/bin/env bash
# PLAN-01 acceptance script (M0 §17 + M1, §13 rows M0/M1). Everything under ./store,
# ./artifacts, ./bridge-state is runtime state and git-ignored by the source repo (§19.4).
# Run from the repo root. Real engine substitute: fixtures replay via /bin/cat — the line
# reader and the store contract are the real ones (full engine supervision: P2).
set -euo pipefail
cd "$(dirname "$0")"
pass=0
ok() { pass=$((pass+1)); echo "PASS $1"; }
die() { echo "FAIL $1"; exit 1; }

WORK=$(mktemp -d)
cleanup() {
  if [ -d store.hidden ] && [ ! -d store ]; then mv store.hidden store || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT
LEM="./target/debug/lem"

echo "== 0. build + unit tests =="
if ! cargo build -q 2>/dev/null; then die "workspace build"; fi
TEST_LOG="$WORK/cargo-test.log"
if ! CARGO_TERM_COLOR=never cargo test --workspace >"$TEST_LOG" 2>&1; then
  cat "$TEST_LOG" >&2
  die "unit tests (cargo test --workspace exited non-zero)"
fi
if ! python3 - "$TEST_LOG" <<'EOF'
import re, sys
txt = open(sys.argv[1], encoding="utf-8", errors="replace").read()
rows = re.findall(
    r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored",
    txt,
    re.M,
)
assert rows, "cargo test produced no 'test result:' lines"
bad = [r for r in rows if r[0] != "ok" or int(r[2]) != 0]
assert not bad, f"failing test harnesses: {bad}"
ok_rows = [r for r in rows if r[0] == "ok"]
assert ok_rows, "no 'test result: ok' lines"
passed = sum(int(r[1]) for r in ok_rows)
ignored = sum(int(r[3]) for r in ok_rows)
assert any(int(r[1]) > 0 for r in ok_rows), "no tests actually ran"
assert passed >= 16, f"expected >=16 passing tests, got {passed}"
print(f"cargo test: {passed} passed across {len(ok_rows)} harnesses ({ignored} ignored)")
EOF
then die "unit tests summary gate"; fi
ok "workspace builds, cargo test exit-status gate green, >=16 passed, 0 failed"

echo "== 1. fresh store, definition + interfaces (M0 §17.1/§17.5) =="
rm -rf store store.hidden artifacts bridge-state
$LEM store init
if ! $LEM definition commit --store store --from definitions/strata --reason "M0 seed" >/dev/null; then
  die "definition commit"
fi
if ! python3 - store <<'EOF'
import hashlib, re, subprocess, sys
store = sys.argv[1]
msg = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s%n%n%b"]).decode()
assert msg.splitlines()[0] == "definition: strata updated", msg.splitlines()[0]
assert "actor: cli:operator" in msg, msg
assert "reason: M0 seed" in msg, msg
assert re.search(r"^Lem-Actor: cli:operator$", msg, re.M), msg
assert re.search(r"^Lem-Date: \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$", msg, re.M), msg
for rel in ("definitions/strata/definition.toml", "definitions/strata/extract.toml"):
    blob = subprocess.check_output(["git", "-C", store, "show", "HEAD:" + rel])
    rev = hashlib.sha256(blob).hexdigest()[:16]
    assert f"Lem-Revision: {rev}" in msg, f"missing Lem-Revision {rev} for {rel}"
def_blob = subprocess.check_output(["git", "-C", store, "show", "HEAD:definitions/strata/definition.toml"])
drev = hashlib.sha256(def_blob).hexdigest()[:16]
assert f"Lem-Definition: strata@{drev}" in msg, msg
print("definition commit: subject + actor/reason/Lem-Actor/Lem-Date/Lem-Revision/Lem-Definition exact")
EOF
then die "definition commit metadata/trailers"; fi
$LEM tools render --out store/interface/tools.json >/dev/null
if ! git -C store add -- interface/tools.json >/dev/null 2>&1; then die "stage interface/tools.json"; fi
if ! git -C store commit -q -m "interface: tools.json rendering (§5)"; then die "commit interface/tools.json"; fi
if ! git -C store ls-files --error-unmatch interface/tools.json >/dev/null 2>&1; then
  die "interface/tools.json is not tracked"
fi
if ! git -C store show HEAD:interface/tools.json | diff -u - <($LEM tools list --json) >/dev/null; then
  die "committed HEAD:interface/tools.json != lem tools list --json"
fi
ok "git store init + definition commit (trailers) + interface/tools.json tracked & byte-identical to CLI"

echo "== 2. bridges a/b: same definition, same model (§17.4 duplicate case) =="
$LEM bridge new --store store --bridge qwen4-eval-a --definition strata --model unsloth-UD-IQ4_XS \
  --model-sha sha-demo --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/strata-mixed.log \
  --heartbeat 0.5 --env PATH=/usr/bin:/bin >/dev/null
$LEM bridge new --store store --bridge qwen4-eval-b --definition strata --model unsloth-UD-IQ4_XS \
  --model-sha sha-demo --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/cr-progress.log \
  --heartbeat 0.5 >/dev/null
$LEM bridge new --store store --bridge gap-c --definition strata --model none \
  --exe /bin/sh --cwd "$PWD" --argv -c --argv 'echo strata generate: dense weights loading; sleep 1.6; echo done' \
  --heartbeat 1.0 >/dev/null
$LEM bridge new --store store --bridge trap-d --definition strata --model none \
  --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/unless-trap.log --heartbeat 0.5 >/dev/null
$LEM bridge new --store store --bridge silent-d --definition strata --model none \
  --exe /bin/sh --cwd "$PWD" --argv tests/fixtures/silent-60s.sh \
  --env SILENCE_SECS=1.6 --heartbeat 1.0 >/dev/null
ok "bridges created: qwen4-eval-a/b (same definition+model), gap-c, trap-d, silent-d"

# §4.5 reserved words and bad slug shapes: refusal must carry the reason, and NOT create a config.
reject_bad_name() {
  local name="$1" rc=0 out
  out=$($LEM bridge new --store store --bridge "$name" --definition strata --model none \
        --exe /bin/true --cwd "$PWD" --heartbeat 0.5 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "bad bridge name '$name' was accepted"
  printf '%s\n' "$out" | grep -q "bad bridge name" \
    || die "bridge name '$name' rejected without §4.5 reason: $out"
  [ ! -e "store/bridges/$name" ] || die "rejected bridge name '$name' wrote a config"
}
c64=$(printf 'c%.0s' {1..64})
[ "${#c64}" -eq 64 ] || die "64-char probe name construction"
for bad in list new AB a "$c64"; do reject_bad_name "$bad"; done

if ! slug_out=$($LEM bridge new --store store --bridge smoke-ok-1 --definition strata --model none \
      --exe /bin/true --cwd "$PWD" --heartbeat 0.5 2>&1); then
  die "accepted slug smoke-ok-1 failed: $slug_out"
fi
printf '%s\n' "$slug_out" | grep -q '"bridge": "smoke-ok-1"' \
  || die "accepted slug smoke-ok-1 missing from output: $slug_out"
test -f store/bridges/smoke-ok-1/desired.toml || die "accepted slug smoke-ok-1 not persisted"
git -C store show HEAD:bridges/smoke-ok-1/desired.toml > "$WORK/slug-desired.toml"
if ! grep -q 'bridge = "smoke-ok-1"' "$WORK/slug-desired.toml"; then
  die "accepted slug smoke-ok-1 not committed"
fi
ok "reserved/short/uppercase/overlong names refused with §4.5 reason (no config), slug smoke-ok-1 accepted & committed"

echo "== 3. M1: 3 arg edits + 2 env edits + 1 extraction rule — six mutations, one commit each =="
base_before=$(git -C store rev-parse HEAD)
c_before=$(git -C store rev-list --count HEAD)
$LEM bridge set --store store --bridge qwen4-eval-a \
  --argv-append tests/fixtures/no-timestamps.log --reason "M1 arg edit 1: append fixture" >/dev/null
$LEM bridge set --store store --bridge qwen4-eval-a \
  --env STRATA_SSD_KEEPALIVE=0 --reason "M1 env edit 1: keepalive" >/dev/null
$LEM bridge set --store store --bridge qwen4-eval-a \
  --env LEM_TOKEN=secret:demo_token --reason "M1 env edit 2: secret ref" >/dev/null
$LEM bridge set --store store --bridge gap-c \
  --argv-append noop-arg-1 --reason "M1 arg edit 2: extra sh arg" >/dev/null
$LEM bridge set --store store --bridge gap-c \
  --argv-append noop-arg-2 --reason "M1 arg edit 3: second extra sh arg" >/dev/null
$LEM extract append --store store --name strata --block '[error.oom]
any_of = ["out of memory", "bad_alloc"]
unless = ["no error"]
event = "oom"' --reason "M1 extraction rule edit: error.oom" >/dev/null
c_after=$(git -C store rev-list --count HEAD)
[ "$((c_after - c_before))" -eq 6 ] || die "expected 6 commits, got $((c_after - c_before))"
EXTRACT_COMMIT=$(git -C store rev-parse HEAD)
if ! python3 - store "$base_before" <<'EOF'
import hashlib, re, subprocess, sys
store, base_before = sys.argv[1], sys.argv[2]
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
    assert re.search(r"^Lem-Date: \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$", msg, re.M), f"{sha}: missing Lem-Date\n{msg}"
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
        drev = hashlib.sha256(defblob).hexdigest()[:16]
        assert re.search(rf"^Lem-Definition: strata@{drev}$", msg, re.M), f"{sha}: missing Lem-Definition strata@{drev}\n{msg}"
    else:
        assert "Lem-Definition:" not in msg, f"{sha}: bridge commit carries Lem-Definition\n{msg}"
print("M1: 6 commits — subjects + actor/reason/Lem-Actor/Lem-Date/Lem-Revision(/Lem-Definition) exact")
EOF
then die "M1 commit matrix"; fi
ok "M1: 3 arg edits + 2 env edits + 1 extraction rule = 6 commits; subjects + trailers exact"

echo "== 4. push bundles; secrets stay references in git and in the bundle (§4.4) =="
grep -q "secret:demo_token" store/bridges/qwen4-eval-a/desired.toml || die "secret ref in git config"
! grep -rq "lem-demo-value" store/ || die "plaintext secret in git"
mkdir -p bridge-state/secrets && printf 'lem-demo-value' > bridge-state/secrets/demo_token
chmod 400 bridge-state/secrets/demo_token
for b in qwen4-eval-a qwen4-eval-b gap-c trap-d silent-d; do
  if ! $LEM bridge push --store store --state bridge-state --bridge "$b" > "$WORK/push-$b.json"; then
    die "bridge push $b"
  fi
  test -f "bridge-state/bridges/$b/bundle.json" || die "bundle missing for $b"
done
! grep -rq "lem-demo-value" bridge-state/bridges/ || die "secret value in a bundle"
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
ART_A=$(run_artifact_sha "$WORK/run-a-online.json")
ART_B=$(run_artifact_sha "$WORK/run-b-online.json")
ART_C=$(run_artifact_sha "$WORK/run-gap-online.json")
ART_T=$(run_artifact_sha "$WORK/run-trap-online.json")
ART_S=$(run_artifact_sha "$WORK/run-silent-online.json")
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
if ! python3 - "$F_A" store/bridges/qwen4-eval-a/desired.toml store/definitions/strata/definition.toml <<'EOF'
import hashlib, json, re, sys
F_A, desired_path, def_path = sys.argv[1:4]
recs = [json.loads(l) for l in open(F_A, encoding="utf-8") if l.strip()]
assert len(recs) == 24, f"expected 24 records (20 mixed + 4 no-timestamp), got {len(recs)}"
assert all(r.get("kind") == "line" for r in recs), "non-line record in a plain fixture run"
assert [r["seq"] for r in recs] == list(range(1, len(recs) + 1)), "seq must be 1..N with no gaps"
ts_re = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$")
for r in recs:
    ts = r["ingest_ts"]
    assert ts_re.match(ts), f"ingest_ts not RFC3339 with ms: {ts}"
    assert 0 <= int(ts[11:13]) <= 23 and 0 <= int(ts[14:16]) <= 59 and 0 <= int(ts[17:19]) <= 59
monos = [r["mono_ns"] for r in recs]
assert all(isinstance(x, int) for x in monos)
assert all(a < b for a, b in zip(monos, monos[1:])), "mono_ns not strictly increasing"

desired_rev = hashlib.sha256(open(desired_path, "rb").read()).hexdigest()[:16]
def_txt = open(def_path, encoding="utf-8").read()
section = None
dver = None
for line in def_txt.splitlines():
    s = line.strip()
    if s.startswith("[") and s.endswith("]"):
        section = s
    elif section == "[id]":
        m = re.match(r"version\s*=\s*(\d+)", s)
        if m:
            dver = int(m.group(1))
assert dver is not None, "definition.toml [id].version missing"
assert all(r["engine_id"] == "qwen4-eval-a" for r in recs)
assert all(r["config_rev"] == desired_rev for r in recs), "config_rev mismatch"
assert all(r["definition_rev"] == dver for r in recs), "definition_rev mismatch"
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

# The 4 lines from no-timestamps.log: ingest source, no ts_native.
nots_starts = [
    "strata serve: engine warm, no native timestamps",
    "strata generate: the SSD is kept awake",
    "strata verify: captured the 1-token window",
    "strata serve: prompt 4096 tokens",
]
nots = [r for r in recs if any(r["raw"].startswith(p) for p in nots_starts)]
assert len(nots) == 4, f"expected 4 no-timestamps lines, got {len(nots)}"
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

# OOM event on the one CUDA OOM line; the 'no error' trap lines stay non-error.
oom = [r for r in recs if r.get("event") == "oom"]
assert len(oom) == 1 and oom[0]["level"] == "error", f"oom event wrong: {oom}"
assert oom[0]["raw"] == "strata serve: CUDA error: out of memory allocating 2048 MiB on CUDA0"
trap_lines = [r for r in recs if "no error" in r["raw"]]
assert trap_lines and all(r["level"] != "error" and r.get("event") != "oom" for r in trap_lines), "unless-clause failed"

# model_loaded typed event: exactly one, seconds 1.8.
loaded = [r for r in recs if r.get("event") == "model_loaded"]
assert len(loaded) == 1 and loaded[0]["raw"].startswith("strata-vision: model files loaded in 1.8 s")
assert abs(loaded[0]["fields"]["seconds"] - 1.8) < 1e-9, loaded

# blank line preserved as raw "" with seq 3
assert recs[2]["raw"] == "" and recs[2]["level"] == "info"
print("records", len(recs), "exact: seq 1..24, native=3, ingest=21, tok/s", tps, "vram", vram)
EOF
then die "record assertions"; fi
ok "M0: 24 records exact — seq 1..24, RFC3339-ms ingest_ts, mono_ns increasing, native ts values, ingest no ts_native, tok/s [50.0,81.4,52.5,50.0], WARNING→warn, vram {20.68,19.61}"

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
print("cr records", len(recs), "one seq=1, 1 line +", len(parts) - 1, "update events")
EOF
then die "cr assertions"; fi
ok "M0: 400 \\r updates on one line = one seq (==1), 1 line + 399 update events, raws match fixture (§6.1)"

# §6 gap marker (gap-c): kinds Line→Gap→Line, raw=="", idle_s >= heartbeat_s, distinct seqs, level=gap.
if ! python3 - "$F_C" store/bridges/gap-c/desired.toml <<'EOF'
import json, re, sys
recs = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
desired = open(sys.argv[2], encoding="utf-8").read()
m = re.search(r"^heartbeat_s\s*=\s*([0-9.]+)\s*$", desired, re.M)
assert m, "heartbeat_s missing from desired.toml"
heartbeat = float(m.group(1))
kinds = [r["kind"] for r in recs]
assert kinds == ["line", "gap", "line"], f"expected Line,Gap,Line, got {kinds} (records {len(recs)})"
assert [r["seq"] for r in recs] == [1, 2, 3], "seq must be distinct and contiguous"
gap = recs[1]
assert gap["level"] == "gap", f"gap level: {gap['level']}"
assert gap["raw"] == "", f"gap raw must be empty: {gap['raw']!r}"
assert gap["ts_source"] == "ingest" and "ts_native" not in gap and "event" not in gap
assert isinstance(gap.get("idle_s"), (int, float)) and gap["idle_s"] >= heartbeat, (
    f"idle_s {gap.get('idle_s')} < heartbeat_s {heartbeat}"
)
assert recs[0]["raw"] == "strata generate: dense weights loading"
assert recs[2]["raw"] == "done"
print(f"gap-c: Line,Gap,Line seqs 1,2,3 idle_s {gap['idle_s']} >= heartbeat {heartbeat} level=gap raw=''")
EOF
then die "gap marker assertions"; fi
ok "M0: silence emits Line→Gap→Line marker (raw='', idle_s>=heartbeat_s, distinct seq, level=gap) (§6)"

# V7: tests/fixtures/silent-60s.sh exercised as a dedicated scaled mini-run.
if ! python3 - "$F_S" store/bridges/silent-d/desired.toml <<'EOF'
import json, re, sys
recs = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
desired = open(sys.argv[2], encoding="utf-8").read()
m = re.search(r"^heartbeat_s\s*=\s*([0-9.]+)\s*$", desired, re.M)
assert m and "SILENCE_SECS" in desired, "silent bridge must set SILENCE_SECS + heartbeat_s"
heartbeat = float(m.group(1))
assert re.search(r'^SILENCE_SECS\s*=\s*"\d+(\.\d+)?\s*"\s*$', desired, re.M) or 'SILENCE_SECS = "1.6"' in desired, desired
kinds = [r["kind"] for r in recs]
assert kinds == ["line", "gap", "line"], f"expected Line,Gap,Line, got {kinds} ({len(recs)} records)"
assert [r["seq"] for r in recs] == [1, 2, 3]
gap = recs[1]
assert gap["level"] == "gap" and gap["raw"] == ""
assert isinstance(gap.get("idle_s"), (int, float)) and gap["idle_s"] >= heartbeat, gap
assert recs[0]["raw"] == "strata generate: dense weights loading"
assert recs[2]["raw"] == "strata-vision: model files loaded in 1.7 s"
assert recs[2].get("event") == "model_loaded", recs[2]
assert abs(recs[2]["fields"]["seconds"] - 1.7) < 1e-9, recs[2]
print(f"silent-60s.sh (SILENCE_SECS scaled, heartbeat {heartbeat}): Line,Gap,Line, gap idle_s {gap['idle_s']}, load 1.7s event")
EOF
then die "silent-60s.sh mini-run assertions"; fi
ok "M0 §17.6: tests/fixtures/silent-60s.sh scaled mini-run emits gap and keeps model_loaded 1.7 s event"

# V6: [error.oom] any_of + unless trap with a genuine any_of token, plus any_of-only sibling.
if ! python3 - "$F_T" <<'EOF'
import json, sys
recs = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
assert len(recs) == 2 and [r["seq"] for r in recs] == [1, 2]
r0, r1 = recs
assert r0["raw"] == "strata serve: CUDA error: out of memory allocating 1024 MiB (no error reported)"
assert "out of memory" in r0["raw"] and "no error" in r0["raw"]
assert r0["level"] != "error", f"unless clause did not excuse any_of token: {r0}"
assert r0.get("event") is None, f"trap line became an event: {r0}"
assert r1["raw"] == "strata serve: CUDA error: out of memory allocating 2048 MiB on CUDA0"
assert "out of memory" in r1["raw"] and "no error" not in r1["raw"]
assert r1["level"] == "error" and r1.get("event") == "oom", f"any_of-only sibling did not fire: {r1}"
assert sum(1 for r in recs if r.get("event") == "oom") == 1
print("unless trap: line 1 any_of+unless excused (no error/oom), line 2 any_of-only fires oom")
EOF
then die "unless trap assertions"; fi
ok "M0 §7: [error.oom] any_of+unless trap genuinely excused, any_of-only sibling fires oom"

# V4: run record exact cross-links (log ↔ config_rev ↔ definition_rev ↔ artifact sha ↔ run_id).
if ! python3 - "$F_A" store/bridges/qwen4-eval-a/history/index.jsonl \
    store/bridges/qwen4-eval-a/desired.toml store/definitions/strata/definition.toml store <<'EOF'
import hashlib, json, re, subprocess, sys
F_A, idx_path, desired_path, def_path, store = sys.argv[1:6]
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
def_txt = open(def_path, encoding="utf-8").read()
section = None
dver = None
for line in def_txt.splitlines():
    s = line.strip()
    if s.startswith("[") and s.endswith("]"):
        section = s
    elif section == "[id]":
        m = re.match(r"version\s*=\s*(\d+)", s)
        if m:
            dver = int(m.group(1))
assert dver is not None, "definition [id].version missing"
assert o["definition_rev"] == dver, f"definition_rev {o['definition_rev']} != definition revision {dver}"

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
assert o["model_sha256"] == "sha-demo"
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
assert re.search(r"^Lem-Date: \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$", msg, re.M), msg
idx_rev = hashlib.sha256(open(idx_path, "rb").read()).hexdigest()[:16]
meta_rev = hashlib.sha256(open(meta_path, "rb").read()).hexdigest()[:16]
assert f"Lem-Revision: {idx_rev}" in msg, "index revision trailer missing"
assert f"Lem-Revision: {meta_rev}" in msg, "meta revision trailer missing"
assert "Lem-Definition:" not in msg, "run commit must not claim definition edit"
print(f"run record bound: run_id={run_id} config_rev={o['config_rev']} def_rev={o['definition_rev']} artifact={artifact_sha[:16]}… records={c['records']}")
EOF
then die "run record binding"; fi
ok "M0: run record exact cross-links — open config_rev/definition_rev, close artifact_sha256/records/run_id/engine_id, meta + commit trailers"

echo "== 5b. §4.4 secret values printed by the engine are scrubbed by the bridge itself =="
PLANTED_SECRET='lem-planted-secret-probe-7f3a'
mkdir -p bridge-state/secrets
printf '%s' "$PLANTED_SECRET" > bridge-state/secrets/print_probe_key
chmod 400 bridge-state/secrets/print_probe_key
if ! $LEM bridge new --store store --bridge secret-print-f --definition strata --model none \
      --exe /bin/sh --cwd "$PWD" --argv -c --argv 'echo "API_KEY=$API_KEY"; echo ok' \
      --env API_KEY=secret:print_probe_key --heartbeat 0.5 >/dev/null; then
  die "secret-print bridge new"
fi
if ! $LEM bridge push --store store --state bridge-state --bridge secret-print-f >/dev/null; then
  die "secret-print bridge push"
fi
if ! $LEM bridge run --store store --state bridge-state --artifacts artifacts \
      --bridge secret-print-f --online --reason "secret scrub probe" > "$WORK/run-secret.json"; then
  die "secret-print run"
fi
ART_SP=$(run_artifact_sha "$WORK/run-secret.json")
F_SP="artifacts/${ART_SP:0:2}/$ART_SP.jsonl"
test -f "$F_SP" || die "secret-print artifact missing"
[ "$(sha256sum "$F_SP" | awk '{print $1}')" = "$ART_SP" ] || die "secret-print artifact sha mismatch"
if ! python3 - "$PLANTED_SECRET" "$WORK/run-secret.json" "$F_SP" <<'EOF'
import json, os, sys
needle, run_json, artifact = sys.argv[1:4]
run = json.load(open(run_json, encoding="utf-8"))
assert run["records"] > 0, "secret-print run produced no records"
recs = [json.loads(l) for l in open(artifact, encoding="utf-8") if l.strip()]
assert recs, "secret-print artifact empty"
assert len(recs) == run["records"], f"artifact records {len(recs)} != run records {run['records']}"
blob = json.dumps(recs, ensure_ascii=False)
assert needle not in blob, f"artifact record leaked planted secret: {blob}"
assert any(r.get("raw") == "API_KEY=[redacted]" for r in recs), (
    f"printed secret line not scrubbed to [redacted]: {recs}"
)
wal = os.path.join(run["wal"], run["run_id"] + ".jsonl")
assert os.path.isfile(wal), f"secret-print WAL missing: {wal}"
wal_txt = open(wal, encoding="utf-8", errors="replace").read()
assert needle not in wal_txt, f"WAL leaked planted secret: {wal_txt}"
# No artifact jsonl, WAL file, or status/rendered/bundle file anywhere under the three
# runtime roots may contain the literal secret. The read-only secrets dir itself is its
# one legitimate home and is excluded.
secrets_dir = os.path.abspath(os.path.join("bridge-state", "secrets"))
hits = []
for root in ("store", "artifacts", "bridge-state"):
    for dirpath, dirnames, filenames in os.walk(root):
        if os.path.abspath(dirpath) == secrets_dir or os.path.abspath(dirpath).startswith(secrets_dir + os.sep):
            dirnames[:] = []
            continue
        for fn in filenames:
            p = os.path.join(dirpath, fn)
            try:
                data = open(p, "rb").read()
            except OSError:
                continue
            if needle.encode() in data:
                hits.append(p)
assert not hits, f"planted secret leaked into runtime state files: {hits}"
print(f"secret scrub: {len(recs)} records non-empty, API_KEY=[redacted], 0 leaks in store/ artifacts/ bridge-state/")
EOF
then die "secret-scrub leak guard"; fi
ok "M0 §4.4: engine-printed resolved secret scrubbed to [redacted] — no leak in any artifact jsonl, WAL, or status/rendered state file under store/ artifacts/ bridge-state/; run produced records"

echo "== 6. kill the server: bridge boots from the persisted bundle alone (§17.4) =="
wal_dir="bridge-state/bridges/qwen4-eval-a/wal"
wal_before=$(find "$wal_dir" -maxdepth 1 -type f -name '*.jsonl' | wc -l)
[ "$wal_before" -ge 1 ] || die "no online WAL entry before offline drill"
head_store=$(git -C store rev-parse HEAD)
mv store store.hidden
if ! $LEM bridge run --state bridge-state --bridge qwen4-eval-a > "$WORK/run-a-offline.json"; then
  mv store.hidden store || true
  die "offline bridge run failed (store restored by trap on exit)"
fi
mv store.hidden store
[ "$head_store" = "$(git -C store rev-parse HEAD)" ] || die "offline run touched git history"
wal_after=$(find "$wal_dir" -maxdepth 1 -type f -name '*.jsonl' | wc -l)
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
if ! diff -u <($LEM tools list --json) store/interface/tools.json >/dev/null; then
  die "CLI tools list --json vs store/interface/tools.json differ"
fi
if ! git -C store show HEAD:interface/tools.json | diff -u - <($LEM tools list --json) >/dev/null; then
  die "committed HEAD:interface/tools.json vs CLI tools list --json differ"
fi
mcp_call() {
  local req="$1" outfile="$2"
  printf '%s\n' "$req" | $LEM mcp --store store --artifacts artifacts > "$WORK/$outfile"
}
mcp_call '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' mcp-list.json
if ! python3 - "$WORK/mcp-list.json" store/interface/tools.json <<'EOF'
import json, sys
resp = json.load(open(sys.argv[1], encoding="utf-8"))
recs = json.load(open(sys.argv[2], encoding="utf-8"))
assert resp["jsonrpc"] == "2.0" and resp["id"] == 1, resp
mcp = resp["result"]["tools"]
assert [t["name"] for t in mcp] == [r["name"] for r in recs]
for m, r in zip(mcp, recs):
    assert m["description"] == r["description"] and m["inputSchema"] == r["input_schema"]
for r in recs:
    assert {"name", "description", "input_schema", "output_schema", "mutating", "cost_class", "requires_role", "example"} <= set(r)
print("door identity: MCP tools/list matches tools.json names/description/inputSchema; record fields intact")
EOF
then die "MCP vs CLI/JSON surface"; fi
ok "M0: tools.json == committed HEAD == CLI == MCP tools/list (payload identity)"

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

echo "== 8. rollback drill: git revert extract-rule commit, re-run, behavior restored (§5) =="
pre_revert_count=$(git -C store rev-list --count HEAD)
pre_revert_heads=$(git -C store rev-list HEAD)
if ! git -C store revert --no-edit "$EXTRACT_COMMIT" > "$WORK/revert.log" 2>&1; then
  cat "$WORK/revert.log" >&2
  die "git revert extract-rule commit failed"
fi
post_revert_count=$(git -C store rev-list --count HEAD)
[ "$post_revert_count" -eq "$((pre_revert_count + 1))" ] || die "revert did not add exactly one commit"
if ! git -C store merge-base --is-ancestor "$EXTRACT_COMMIT" HEAD; then
  die "original extract commit is no longer in history (rewrite)"
fi
for sha in $pre_revert_heads; do
  if ! git -C store merge-base --is-ancestor "$sha" HEAD; then die "history rewrite: $sha no longer an ancestor"; fi
done
git -C store log --format=%s > "$WORK/store-subjects.txt"
if ! grep -Fxq 'extract: append rule to strata' "$WORK/store-subjects.txt"; then
  die "original extract commit subject vanished from history"
fi
if [ -n "$(git -C store status --porcelain)" ]; then die "revert left dirty store state"; fi
if ! python3 - store <<'EOF'
import re, subprocess, sys
store = sys.argv[1]
def_txt = open(store + "/definitions/strata/definition.toml", encoding="utf-8").read()
id_block = def_txt.split("[id]", 1)[1]
m = re.search(r"^version\s*=\s*(\d+)\s*$", id_block, re.M)
assert m and int(m.group(1)) == 1, f"definition revision after revert should be 1: {def_txt[:120]}"
ext_txt = open(store + "/definitions/strata/extract.toml", encoding="utf-8").read()
assert not any(line.strip() == "[error.oom]" for line in ext_txt.splitlines()), "error.oom table still present after revert"
files = subprocess.check_output(["git", "-C", store, "show", "--name-only", "--format=", "HEAD"]).decode().split()
assert set(files) == {"definitions/strata/definition.toml", "definitions/strata/extract.toml"}, files
subj = subprocess.check_output(["git", "-C", store, "log", "-1", "--format=%s", "HEAD"]).decode().strip()
assert subj == 'Revert "extract: append rule to strata"', subj
print("revert commit:", subj, "| files:", sorted(files), "| definition rev 1, error.oom table gone")
EOF
then die "rollback definition/change-set state"; fi
if ! $LEM bridge push --store store --state bridge-state --bridge qwen4-eval-a > "$WORK/push-a-revert.json"; then
  die "re-push after revert"
fi
if ! $LEM bridge run --store store --state bridge-state --artifacts artifacts --bridge qwen4-eval-a \
      --online --reason "rollback re-run" > "$WORK/run-a-revert.json"; then
  die "rollback re-run failed"
fi
ART_R=$(run_artifact_sha "$WORK/run-a-revert.json")
F_R="artifacts/${ART_R:0:2}/$ART_R.jsonl"
test -f "$F_R" || die "rollback artifact missing"
[ "$(sha256sum "$F_R" | awk '{print $1}')" = "$ART_R" ] || die "rollback artifact sha mismatch"
[ "$ART_R" != "$ART_A" ] || die "rollback artifact did not change (oom rule still active)"
if ! python3 - "$ART_A" "$F_A" "$ART_R" "$F_R" store \
    "$WORK/push-a-revert.json" "$WORK/run-a-revert.json" "$WORK/push-qwen4-eval-a.json" <<'EOF'
import hashlib, json, os, sys
art_a, f_a, art_r, f_r, store, push_r, run_r, push_orig = sys.argv[1:9]
orig_recs = [json.loads(l) for l in open(f_a, encoding="utf-8") if l.strip()]
assert any(r.get("event") == "oom" for r in orig_recs), "original artifact must carry the oom event"
recs = [json.loads(l) for l in open(f_r, encoding="utf-8") if l.strip()]
assert len(recs) == len(orig_recs), f"re-run records {len(recs)} != original {len(orig_recs)}"
assert not any(r.get("event") == "oom" for r in recs), (
    f"oom event survived the revert: {[r for r in recs if r.get('event') == 'oom']}"
)
oom_line = [r for r in recs if "out of memory" in r.get("raw", "")]
assert oom_line, "out-of-memory raw line disappeared (raw bytes are never rewritten)"
assert all(r["level"] != "error" and r.get("event") != "oom" for r in oom_line), oom_line
assert oom_line[0]["level"] == "info" and oom_line[0]["ts_source"] == "ingest", oom_line[0]
assert all(r["config_rev"] == oom_line[0]["config_rev"] for r in recs)
assert all(r["definition_rev"] == 1 for r in recs), "re-run records must carry reverted definition_rev=1"

desired_path = store + "/bridges/qwen4-eval-a/desired.toml"
desired_rev = hashlib.sha256(open(desired_path, "rb").read()).hexdigest()[:16]
push_o = json.load(open(push_orig, encoding="utf-8"))
push_n = json.load(open(push_r, encoding="utf-8"))
run_n = json.load(open(run_r, encoding="utf-8"))
assert push_o["definition_rev"] == 2, push_o
assert push_n["definition_rev"] == 1, push_n
assert push_o["config_rev"] == desired_rev == push_n["config_rev"], "desired config revision changed unexpectedly"
assert run_n["bundle_sha256"] == push_n["bundle_sha256"], "re-run bundle sha != re-pushed bundle sha"
assert push_n["bundle_sha256"] != push_o["bundle_sha256"], "bundle sha unchanged after rule revert"
assert run_n["records"] == len(recs)

bundle = json.load(open("bridge-state/bridges/qwen4-eval-a/bundle.json", encoding="utf-8"))
assert bundle["definition_rev"] == 1, bundle["definition_rev"]
assert not any(line.strip() == "[error.oom]" for line in bundle["extraction_spec"].splitlines()), (
    "bundled extraction spec still carries [error.oom]"
)

idx = [json.loads(l) for l in open(store + "/bridges/qwen4-eval-a/history/index.jsonl", encoding="utf-8") if l.strip()]
opens = [l for l in idx if l["kind"] == "open"]
closes = [l for l in idx if l["kind"] == "close"]
assert len(opens) == 2 and len(closes) == 2, f"opens {len(opens)} closes {len(closes)}"
assert [o["definition_rev"] for o in opens] == [2, 1], opens
assert all(o["config_rev"] == desired_rev for o in opens), "config_rev changed across revert"
assert closes[0]["artifact_sha256"] == art_a and closes[1]["artifact_sha256"] == art_r
assert closes[0]["records"] == len(orig_recs) and closes[1]["records"] == len(recs)
assert closes[1]["run_id"] == run_n["run_id"], (closes[1]["run_id"], run_n["run_id"])
# original artifact + original run record survive in the content-addressed store
assert os.path.isfile(f_a) and hashlib.sha256(open(f_a, "rb").read()).hexdigest() == art_a
assert any(c["artifact_sha256"] == art_a for c in closes), "original run record lost from index"
print(f"rollback re-run: {len(recs)} records, oom gone, definition_rev 1, bundle sha {push_n['bundle_sha256'][:16]}… (was {push_o['bundle_sha256'][:16]}…), old artifact {art_a[:16]}… kept")
EOF
then die "rollback re-run behavior assertions"; fi
ok "rollback drill: revert removes oom rule — re-run artifact has no oom event, definition_rev back to 1, change set consistent, original commits/artifacts preserved"

# §11 purity gate (hard gate, not a counted check): no engine names anywhere in crates/
! grep -rniE 'strata|qwen|llama|vllm|sglang|ollama|unsloth|iq4' crates/ || die "engine name in crates/ (§11 purity gate)"

# dependency audit: run it when cargo-deny exists, never fake a pass when it does not
if cargo deny --version >/dev/null 2>&1; then
    if ! cargo deny check; then die "cargo-deny"; fi
else
    echo "SKIP cargo-deny (not installed)"
fi

echo
echo "ALL $pass CHECKS PASSED"
