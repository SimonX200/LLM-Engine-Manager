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

echo "== 0. build + unit tests =="
cargo build -q 2>/dev/null
cargo test -q 2>&1 | grep -q "test result: FAILED" && die "unit tests" || true
LEM="./target/debug/lem"
ok "workspace builds, unit tests green (cr/gap/truncation/secret/roundtrip/store/registry)"

echo "== 1. fresh store, definition + interfaces (M0 §17.1/§17.5) =="
rm -rf store artifacts bridge-state
$LEM store init
$LEM definition commit --store store --from definitions/strata --reason "M0 seed" >/dev/null
$LEM tools render --out store/interface/tools.json >/dev/null
git -C store add interface/tools.json >/dev/null 2>&1 || true
git -C store commit -q -m "interface: tools.json rendering (§5)" --allow-empty >/dev/null
grep -q '"name": "engines.list"' store/interface/tools.json || die "tools.json rendering"
ok "git store init + definition commit + interface/tools.json committed"

echo "== 2. bridges a/b: same definition, same model (§17.4 duplicate case) =="
$LEM bridge new --store store --bridge qwen4-eval-a --definition strata --model unsloth-UD-IQ4_XS \
  --model-sha sha-demo --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/strata-mixed.log \
  --heartbeat 0.5 --env PATH=/usr/bin:/bin >/dev/null
$LEM bridge new --store store --bridge qwen4-eval-b --definition strata --model unsloth-UD-IQ4_XS \
  --model-sha sha-demo --exe /bin/cat --cwd "$PWD" --argv tests/fixtures/cr-progress.log \
  --heartbeat 0.5 >/dev/null
$LEM bridge new --store store --bridge gap-c       --definition strata --model none \
  --exe /bin/sh --cwd "$PWD" --argv -c --argv 'echo strata generate: dense weights loading; sleep 1.2; echo done' \
  --heartbeat 0.5 >/dev/null
$LEM bridge new --store store --bridge list --definition strata 2>/dev/null && die "reserved word 'list' accepted"
ok "three bridges + reserved-word refusal (§4.5)"

echo "== 3. M1: 3 arg edits, 2 env edits, 1 extraction rule — one commit each =="
c_before=$(git -C store rev-list --count HEAD)
$LEM bridge set --store store --bridge qwen4-eval-a --argv-append tests/fixtures/no-timestamps.log >/dev/null
$LEM bridge set --store store --bridge qwen4-eval-a --env STRATA_SSD_KEEPALIVE=0 >/dev/null
$LEM bridge set --store store --bridge qwen4-eval-a --env LEM_TOKEN=secret:demo_token >/dev/null
$LEM extract append --store store --name strata --block '[error.oom]
any_of = ["out of memory", "bad_alloc"]
unless = ["no error"]
event = "oom"' >/dev/null
c_after=$(git -C store rev-list --count HEAD)
[ "$((c_after - c_before))" -eq 4 ] || die "expected 4 commits, got $((c_after - c_before))"
git -C store log -1 --pretty=%s | grep -q "append rule to strata" || die "extract commit subject"
ok "M1: 4 mutations = 4 commits, subjects explain each change"

echo "== 4. push bundles; secrets stay references in git and in the bundle (§4.4) =="
grep -q "secret:demo_token" store/bridges/qwen4-eval-a/desired.toml || die "secret ref in git"
! grep -rq "lem-demo-value" store/ || die "plaintext secret in git"
mkdir -p bridge-state/secrets && printf 'lem-demo-value' > bridge-state/secrets/demo_token
chmod 400 bridge-state/secrets/demo_token
$LEM bridge push --store store --state bridge-state --bridge qwen4-eval-a >/dev/null
$LEM bridge push --store store --state bridge-state --bridge qwen4-eval-b >/dev/null
$LEM bridge push --store store --state bridge-state --bridge gap-c >/dev/null
test -f bridge-state/bridges/qwen4-eval-a/bundle.json || die "bundle not persisted"
! grep -q "lem-demo-value" bridge-state/bridges/qwen4-eval-a/bundle.json || die "secret value in bundle"
ok "bundles persisted (atomic), secrets are references everywhere (§4.4)"

echo "== 5. runs: a (mixed+nots), b (cr), c (gap) — §13 M0 acceptance =="
$LEM bridge run --store store --state bridge-state --artifacts artifacts --bridge qwen4-eval-a --online --reason "M0 run a" >/dev/null
$LEM bridge run --store store --state bridge-state --artifacts artifacts --bridge qwen4-eval-b --online --reason "M0 run b" >/dev/null
$LEM bridge run --store store --state bridge-state --artifacts artifacts --bridge gap-c        --online --reason "M0 run c" >/dev/null
ART_A=$(grep -o '"artifact_sha256": *"[0-9a-f]*"' store/bridges/qwen4-eval-a/history/index.jsonl | tail -1 | grep -o '[0-9a-f]\{64\}')
ART_B=$(grep -o '"artifact_sha256": *"[0-9a-f]*"' store/bridges/qwen4-eval-b/history/index.jsonl | tail -1 | grep -o '[0-9a-f]\{64\}')
F_A="artifacts/${ART_A:0:2}/$ART_A.jsonl"; F_B="artifacts/${ART_B:0:2}/$ART_B.jsonl"
[ -f "$F_A" ] && [ -f "$F_B" ] && [ "$ART_A" != "$ART_B" ] || die "artifact collision/missing"
sha256sum "$F_A" | grep -q "$ART_A" || die "artifact sha is not content-addressed"
ok "content-addressed artifacts, distinct runs, no a/b collision"

# every record has seq + ingest_ts; provenance fields present
python3 - "$F_A" <<'EOF'
import json,sys
recs=[json.loads(l) for l in open(sys.argv[1])]
assert recs, "empty artifact"
assert all("seq" in r and "ingest_ts" in r and r["config_rev"] and "definition_rev" in r for r in recs), "provenance missing"
native=[r for r in recs if r["ts_source"]=="native"]
assert len(native)==3, f"expected 3 native-ts lines, got {len(native)}"  # 2 `[strata]` + 1 hhmmss
assert all(r["engine_id"] for r in recs)
oom=[r for r in recs if r.get("event")=="oom"]
assert len(oom)==1 and oom[0]["level"]=="error", f"oom event wrong: {oom}"
trap=[r for r in recs if "no error" in r["raw"]]
assert trap and all(r["level"]!="error" for r in trap), "unless-clause failed"
loaded=[r for r in recs if r.get("event")=="model_loaded"]
assert len(loaded)==1 and abs(loaded[0]["fields"]["seconds"]-1.8)<1e-9, "model_loaded seconds not typed"
tps=[r for r in recs if "decode_toks_per_s" in r.get("fields",{})]
assert len(tps)==4 and tps[0]["fields"]["decode_toks_per_s"]==50.0, "metric capture failed"  # 3 mixed + 1 nots
print("records",len(recs))
EOF
[ $? -eq 0 ] || die "record assertions"
ok "M0: every line seq+ingest_ts; native ts detected purely from spec; OOM rule fires, 'no error' excused; typed event/metrics"

# §6.1: cr file → ONE seq, many update events
python3 - "$F_B" <<'EOF'
import json,collections,sys
recs=[json.loads(l) for l in open(sys.argv[1])]
seqs=collections.Counter(r["seq"] for r in recs)
assert len(seqs)==1, f"expected one seq, got {len(seqs)}"
kinds=collections.Counter(r["kind"] for r in recs)
assert kinds["line"]==1 and kinds["update"]==399 and len(recs)==400, f"{kinds}"
EOF
[ $? -eq 0 ] || die "cr assertions"
ok "M0: 400 \\r updates on one line = one seq, 1 line + 399 update events (§6.1)"

# §6 gap marker
GAPC=$(grep -o '"artifact_sha256": *"[0-9a-f]*"' store/bridges/gap-c/history/index.jsonl | tail -1 | grep -o '[0-9a-f]\{64\}')
grep -q '"kind": *"gap"\|"kind":"gap"' "artifacts/${GAPC:0:2}/$GAPC.jsonl" || die "no gap marker"
ok "M0: silence during load emits a gap marker, not a dead log (§6)"

# run record binds log ↔ config_rev ↔ definition_rev (§13 M0)
python3 - store/bridges/qwen4-eval-a/history/index.jsonl <<'EOF'
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
opens=[l for l in lines if l["kind"]=="open"]; closes=[l for l in lines if l["kind"]=="close"]
assert opens and closes
o,c = opens[-1],closes[-1]
assert o["run_id"]==c["run_id"] and o["config_rev"] and o["definition_rev"] and o["model_sha256"]
assert c["artifact_sha256"] and c["exit_code"]==0 and c["crash_class"]=="ok"
print("run bound ok:", o["run_id"])
EOF
[ $? -eq 0 ] || die "run record binding"
ok "M0: run record commit links log ↔ config_rev ↔ definition_rev"

echo "== 6. kill the server: bridge boots from the persisted bundle alone (§17.4) =="
head_store=$(git -C store rev-parse HEAD)
mv store store.hidden
$LEM bridge run --state bridge-state --bridge qwen4-eval-a >/dev/null  # no --online, no store access
mv store.hidden store
[ "$head_store" = "$(git -C store rev-parse HEAD)" ] || die "offline run touched git"
ls bridge-state/bridges/qwen4-eval-a/wal/ | grep -q jsonl || die "no WAL"
[ "$(ls bridge-state/bridges/qwen4-eval-a/wal/ | wc -l)" -ge 2 ] || die "WAL did not grow offline"
ok "server offline: engine ran from cached bundle, WAL grew, git untouched"

echo "== 7. two doors, one registry (§17.7): CLI vs tools.json vs MCP =="
diff <($LEM tools list --json) store/interface/tools.json || die "CLI vs tools.json differ"
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' \
  | $LEM mcp --store store > /tmp/mcp-list.json
python3 - <<'EOF'
import json
mcp = json.load(open("/tmp/mcp-list.json"))["result"]["tools"]
recs = json.load(open("store/interface/tools.json"))
assert [t["name"] for t in mcp] == [r["name"] for r in recs]
for m, r in zip(mcp, recs):
    assert m["description"] == r["description"] and m["inputSchema"] == r["input_schema"]
print("door identity ok")
EOF
[ $? -eq 0 ] || die "MCP vs CLI/JSON surface"
# same real question through both doors → identical answers
cli_ans=$($LEM logs search --store store --bridge qwen4-eval-a --query "out of memory" --json)
mcp_ans=$(printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"logs.search","arguments":{"bridge":"qwen4-eval-a","query":"out of memory"}}}' \
  | $LEM mcp --store store | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["content"][0]["text"])')
[ "$(echo "$cli_ans" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin),sort_keys=True))')" \
  = "$(echo "$mcp_ans" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin),sort_keys=True))')" ] \
  || die "doors answered differently"
ok "M0: tools.json == CLI == MCP; both doors answer the same question identically"

# §11 purity gate (hard gate, not a counted check): no engine names anywhere in crates/
! grep -rniE 'strata|qwen|llama|vllm|sglang|ollama|unsloth|iq4' crates/ || die "engine name in crates/ (§11 purity gate)"

# dependency audit: run it when cargo-deny exists, never fake a pass when it does not
if cargo deny --version >/dev/null 2>&1; then
    cargo deny check || die "cargo-deny"
else
    echo "SKIP cargo-deny (not installed)"
fi

echo
echo "ALL $pass CHECKS PASSED"
