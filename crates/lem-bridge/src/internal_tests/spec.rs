//! §7 spec unit tests moved verbatim out of the former `lib.rs` inline `mod tests` (T4c).
//! They exercise crate-internal machinery (`parse_spec` + the §7 caps), so per the migration
//! rules they stay unit tests in `src/internal_tests/` rather than the public `tests/` surface.
//! `use super::*` resolves against `spec.rs` (the owner declared this module).
use super::*;
use std::path::{Path, PathBuf};

/// One sample line per case, order-stable, paired with the seed spec above
/// (engine-specific fixture data lives in tests/fixtures/, §11):
/// 0 native ts · 1 time-only ts · 2 no ts · 3 oom · 4 oom trap · 5 WARNING map ·
/// 6 model_loaded · 7 tok/s metric
fn samples() -> Vec<String> {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/spec-samples.log"),
    )
    .expect("tests/fixtures/spec-samples.log")
    .lines()
    .map(str::to_string)
    .collect()
}

fn spec() -> CompiledSpec {
    parse_spec(&spec_toml()).unwrap()
}

/// The spec under test is data, not code (§11): the engine seed from `definitions/`
/// — the only legal source of engine-specific fixtures — plus the generic `[error.oom]`
/// block the seed deliberately leaves out (verify.sh appends it as the M1
/// "rule edit = one commit" step). No engine name appears in this file.
///
/// Selection is explicit, never "whatever sorts first": `LEM_TEST_SEED` names the seed;
/// without an override there must be exactly ONE directory under `definitions/` carrying an
/// `extract.toml` (in this repo that single seed is the default — no engine name may appear
/// in this file, the §11 gate greps `crates/` for them). Ambiguity fails loudly.
fn spec_toml() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let defs = root.join("definitions");
    let path = match std::env::var("LEM_TEST_SEED") {
        Ok(name) => defs.join(name).join("extract.toml"),
        Err(_) => {
            let mut seeds: Vec<PathBuf> = std::fs::read_dir(&defs)
                .unwrap_or_else(|e| panic!("definitions/ at the repo root (§19.1): {e}"))
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir() && p.join("extract.toml").exists())
                .collect();
            assert!(
                seeds.len() == 1,
                "expected exactly one extract.toml seed under definitions/ (or set LEM_TEST_SEED), found {seeds:?}"
            );
            seeds.remove(0).join("extract.toml")
        }
    };
    let mut s =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    // append the generic [error.oom] block only when the seed does not already carry it
    // (a real table header line — the seed's prose may merely mention the name)
    let has_oom = s.lines().any(|l| l.trim_start().starts_with("[error.oom]"));
    if !has_oom {
        s.push_str(
            "\n[error.oom]\nany_of = ['out of memory', 'bad_alloc']\nunless = ['no error']\nevent = \"oom\"\n",
        );
    }
    s
}

#[test]
fn native_ts_only_when_spec_matches() {
    let s = samples();
    let (ts, src, _, _, _) = spec().ingest(&s[0], "2026-12-29");
    assert_eq!(src, TsSource::Native);
    assert_eq!(ts.as_deref(), Some("2026-10-07T21:43:08Z"));
    // a line with no native ts falls back to ingest (§6.4) — and `date_from` handles time-only
    let (ts, src, _, _, _) = spec().ingest(&s[1], "2026-12-29");
    assert_eq!(src, TsSource::Native);
    assert_eq!(ts.as_deref(), Some("2026-12-29T13:10:51.123Z"));
    let (ts, src, _, _, _) = spec().ingest(&s[2], "2026-12-29");
    assert_eq!(src, TsSource::Ingest);
    assert!(ts.is_none());
}

#[test]
fn timestamps_that_do_not_match_the_spec_fall_back_to_ingest() {
    // Negative cases: all carry timestamp-looking text but fail the spec's exact rule
    // shapes. None may be promoted to ts_source=Native or carry ts_native.
    let negatives = [
        // date-time WITHOUT the spec's required prefix brackets
        "2026-10-07 21:43:08 engine started",
        // wrong prefix brackets (the rule's literal prefix does not match)
        "[other] 2026-10-07 21:43:08 engine started",
        // HH:MM:SS without the required .mmm milliseconds
        "13:10:51 still loading",
        // slash-date shape instead of the spec's dash-date
        "2026/10/07 21:43:08 engine started",
    ];
    for line in negatives {
        let (ts, src, _, _, _) = spec().ingest(line, "2026-12-29");
        assert_eq!(src, TsSource::Ingest, "line wrongly accepted as native: {line}");
        assert!(ts.is_none(), "line wrongly got ts_native: {line} -> {ts:?}");
    }
    // The positive shapes still work (spec-samples lines 0 and 1 are covered above too).
    let s = samples();
    let (ts, src, _, _, _) = spec().ingest(&s[1], "2026-12-29");
    assert_eq!(src, TsSource::Native);
    assert_eq!(ts.as_deref(), Some("2026-12-29T13:10:51.123Z"));
}

#[test]
fn error_rule_fires_but_unless_excuses() {
    let s = samples();
    let (_, _, lv, ev, _) = spec().ingest(&s[3], "2026-12-29");
    assert_eq!(lv, "error");
    assert_eq!(ev.as_deref(), Some("oom"));
    // The real log's non-matching trap line: contains "error" but no any_of token at all.
    let (_, _, lv, ev, _) = spec().ingest(&s[4], "2026-12-29");
    assert_eq!(lv, "info", "no-token trap line must stay default info (not merely non-error)");
    assert!(ev.is_none());
    // WARNING maps via value_map
    let (_, _, lv, _, _) = spec().ingest(&s[5], "2026-12-29");
    assert_eq!(lv, "warn");

    // A trap line that genuinely meets any_of AND unless: the unless clause must excuse it.
    let trap: Vec<String> = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/unless-trap.log"),
    )
    .expect("tests/fixtures/unless-trap.log")
    .lines()
    .map(str::to_string)
    .collect();
    assert_eq!(trap.len(), 2);
    assert!(trap[0].contains("out of memory") && trap[0].contains("no error"));
    let (_, _, lv, ev, _) = spec().ingest(&trap[0], "2026-12-29");
    assert_eq!(lv, "info", "unless did not excuse the any_of+unless trap line");
    assert!(ev.is_none(), "trap line must not become an oom event");

    assert!(trap[1].contains("out of memory") && !trap[1].contains("no error"));
    let (_, _, lv, ev, _) = spec().ingest(&trap[1], "2026-12-29");
    assert_eq!(lv, "error", "any_of-only sibling line must fire");
    assert_eq!(ev.as_deref(), Some("oom"));
}

#[test]
fn events_and_metrics_extract_typed() {
    let s = samples();
    let (_, _, _, ev, f) = spec().ingest(&s[6], "2026-12-29");
    assert_eq!(ev.as_deref(), Some("model_loaded"));
    assert_eq!(f["seconds"], serde_json::json!(1.8));
    let (_, _, _, _, f) = spec().ingest(&s[7], "2026-12-29");
    assert_eq!(f["decode_toks_per_s"], serde_json::json!(50.0));
}

/// §7 bridge-side cap 1 (review G3): the whole spec string is bounded at 256 KiB — over
/// the cap the refusal names the limit; exactly at the cap parses.
#[test]
fn spec_string_over_256kib_is_refused_naming_the_limit() {
    let base = "[level.default]\nregex = 'x'\n";
    // pad with a comment line so the TOTAL is exactly at the cap (comment = 2 + n + 1 bytes)
    let pad = MAX_SPEC_BYTES - base.len();
    let at_cap = format!("# {}\n{base}", "x".repeat(pad - 3));
    assert_eq!(at_cap.len(), MAX_SPEC_BYTES);
    assert!(parse_spec(&at_cap).is_ok(), "exactly-at-cap spec must parse");

    let over = format!("# {}\n{base}", "x".repeat(pad - 2));
    assert!(over.len() > MAX_SPEC_BYTES);
    let e = parse_spec(&over).err().unwrap().to_string();
    assert!(
        e.contains(&MAX_SPEC_BYTES.to_string()) && e.contains("cap"),
        "refusal must name the 256 KiB cap: {e}"
    );
}

/// §7 bridge-side cap 2 (review G3): max 64 rules per spec (one rule = one table in any of
/// the five sections) — 65 rules refuse naming the cap; 64 parse.
#[test]
fn more_than_64_rules_is_refused_naming_the_cap() {
    let spec_with = |n: usize| -> String {
        let mut s = String::new();
        for i in 0..n {
            s.push_str(&format!("[event.r{i:02}]\nregex = 'x'\n"));
        }
        s
    };
    assert!(parse_spec(&spec_with(MAX_RULES_PER_SPEC)).is_ok(), "64 rules must parse");
    let e = parse_spec(&spec_with(MAX_RULES_PER_SPEC + 1)).err().unwrap().to_string();
    assert!(
        e.contains("65 rules") && e.contains(&MAX_RULES_PER_SPEC.to_string()),
        "refusal must name the rule count and the cap: {e}"
    );
}

/// §7 bridge-side cap 3 (review G3): per-rule compiled-size limit (128 KiB) — a rule whose
/// compiled program exceeds it refuses naming the RULE and the LIMIT (a 200k-literal
/// pattern compiles beyond the limit while staying under the 256 KiB spec cap).
#[test]
fn oversized_compiled_rule_is_refused_naming_rule_and_limit() {
    let pat = "a".repeat(200_000);
    let spec_text = format!("[level.big]\nregex = '{pat}'\n");
    assert!(
        spec_text.len() <= MAX_SPEC_BYTES,
        "the test pattern must stay under the spec-string cap"
    );
    let e = parse_spec(&spec_text).err().unwrap().to_string();
    assert!(
        e.contains("level.big") && e.contains(&RULE_COMPILED_SIZE_LIMIT.to_string()),
        "refusal must name the offending rule and the size limit: {e}"
    );
}
