//! lem-proto — shared wire types, zero logic (§19). The only thing bridge and server share.
//!
//! ## Canonical definition revision (P2/T1 decision record — PLAN §5.1/§5.2/§5.3)
//!
//! `definition_rev` := first 16 hex chars of sha256 over the definition UNIT bytes:
//! **definition.toml file bytes followed by extract.toml file bytes, in that order**.
//! One unit identity: re-rendering a run needs both the schema/launch and the extraction rules,
//! so both files hash as one revision. `[id].version` (u32) is display metadata only — it may
//! stay in definition.toml but is never used as a revision. The hash is computed server-side in
//! `lem-store` (`Store::definition_unit_rev` for working-tree reads; staged blobs for commit
//! trailers); bundles carry the hash, and bridges never compute a revision from git.
//!
//! ## Dedup key (P2/T1 decision record — PLAN §4.4/§6.1)
//!
//! Log replay dedups by `(run_id, seq, update_idx)`: `seq` alone cannot key `\r`-update records
//! that share it (§6.1). `update_idx` is 0 for a physical line's first record and n for its n-th
//! `\r` update; it is omitted on the wire when 0.
//!
//! ## Zero logic (§19)
//!
//! This crate is serde types, enum wire strings, `sha256_hex`, `content_sha256`, `now_utc`,
//! `strip_utf8_bom` and tiny helpers only — plus the §4.5 bridge-name wire-contract validator
//! (`validate_bridge_name`, a pure string predicate shared by CLI and bridge so the rule is
//! single-sourced). Rendering, bundle validation, supervision and transport live in
//! lem-bridge/later waves (T2/T4/T8).
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// §4.5 bridge name rule — single source for CLI `bridge new` and bridge-side bundle validation.
///
/// Shape: unique lowercase slug `[a-z0-9][a-z0-9._-]{1,62}` ⇒ exactly 2..=63 chars.
/// The spec reserves exactly `list`, `new`, `tune`; the additional CLI verbs are a deliberate
/// superset of §4.5 — namespace protection for CLI verbs (`run`, `push`, `set`, `tools`, `mcp`,
/// `help`). Returns a static reason on rejection (callers keep their own user-facing text).
pub fn validate_bridge_name(s: &str) -> Result<(), &'static str> {
    if s.len() < 2 || s.len() > 63 {
        return Err("slug length must be 2..=63 (§4.5)");
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return Err("slug must start with [a-z0-9] (§4.5)"),
    }
    for c in chars {
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')) {
            return Err("slug allows only [a-z0-9._-] after the first char (§4.5)");
        }
    }
    // §4.5 reserves exactly list/new/tune; run/push/set/tools/mcp/help are a deliberate
    // superset of §4.5 — namespace protection for CLI verbs.
    if ["list", "new", "tune", "run", "push", "set", "tools", "mcp", "help"].contains(&s) {
        return Err("reserved bridge name (§4.5 + CLI verb namespace)");
    }
    Ok(())
}

/// Raw launch template (§4.3, §11 single grammar): all strings are RAW templates
/// (`{{ cfg.* }}`, `{{ env.* }}`, `{{ value }}`, `{{ req.* }}`, `{{ each * }}`). Rendering is
/// bridge-side (T2) — the proto layer renders nothing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LaunchTemplate {
    pub exe: String,
    pub args: Vec<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default)]
    pub ulimits: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_match: Option<String>,
}

/// Model reference carried in the bundle (§4.4). `path` is optional in v1 (Q4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelRef {
    pub name: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// §4.4 update policy: `hot` (reload call), `on_restart`, or `manual` (park + badge).
/// Wire strings are the all-lowercase names §4.4 uses: "hot", "on_restart", "manual".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyPolicy {
    Hot,
    OnRestart,
    Manual,
}

/// Restart-with-backoff policy (§4.2/§4.4): initial delay, max delay, growth factor and the
/// crash-loop threshold (consecutive crashes before the `crash_loop` state parks the engine).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RestartBackoff {
    pub initial_s: f64,
    pub max_s: f64,
    pub factor: f64,
    pub crash_loop_limit: u32,
}

/// §4.4 bridge policy: boot delay, heartbeat gap window, line/log caps, drain timeout,
/// restart backoff and apply policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Policy {
    pub start_delay_s: f64,
    pub heartbeat_s: f64,
    pub max_line_bytes: usize,
    pub max_log_bytes: u64,
    pub drain_timeout_s: f64,
    pub restart_backoff: RestartBackoff,
    pub apply: ApplyPolicy,
}

/// The unit that travels server → bridge (§4.4), wire model v2. Bridge behaviour is determined
/// by this object alone: raw launch templates, validated schema, desired config, extraction
/// spec, model refs, policy, capabilities, optional actions/probe specs, expected rendered
/// argv/env references for drift compare (§10), and the P10 grant placeholder. Secret VALUES
/// never appear — only `secret:<name>` / `env_file:<path>` references (§4.4).
///
/// T2 decision record: the transitional `pre_rendered` launch field (and its `RenderedLaunch`
/// type) from T1 is RETIRED. The Bundle carries only raw launch templates; rendering is
/// bridge-side in `lem-bridge::render` from `launch` + `schema` + `desired` (§11 one grammar).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Bundle {
    /// the operator-chosen bridge name — identity and address (§4.5); validated via
    /// `validate_bridge_name` (single source) in lem-bridge validate + CLI
    pub bridge: String,
    pub definition: String,
    /// canonical definition unit revision: sha256(definition.toml ++ extract.toml)[:16]
    pub definition_rev: String,
    /// revision id of the desired config this bundle was rendered from (§5)
    pub config_rev: String,
    /// raw launch templates (§4.3) — rendered bridge-side in T2 (`lem-bridge::render`)
    pub launch: LaunchTemplate,
    /// validated config schema (§4.3) — opaque JSON value until the schema model lands
    pub schema: serde_json::Value,
    /// desired config (serialized TOML, opaque JSON value)
    pub desired: serde_json::Value,
    /// extract.toml raw text, carried inline so the bridge never needs the store (§4.2)
    pub extraction_spec: String,
    pub model: ModelRef,
    pub policy: Policy,
    /// definition capability flags (§4.3) — opaque JSON value
    pub capabilities: serde_json::Value,
    /// raw actions.toml when the definition ships one (§4.3)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions_toml: Option<String>,
    /// raw probe.toml when the definition ships one (§4.3)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_toml: Option<String>,
    /// expected argv/env as REFERENCES for drift compare (§4.4/§10) — never secret values
    pub expected_rendered: serde_json::Value,
    /// P10 placeholder: cached grant carried in the bundle (§15 ledger continuity)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<serde_json::Value>,
}

impl Bundle {
    /// content hash reported in every status frame (§4.4 "integrity"), covering every field
    /// deterministically (serde field order fixed; JSON maps canonical `BTreeMap` order).
    pub fn content_sha256(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }
}

// ---------------------------------------------------------------- transport frames (JSONL)
//
// Frame kinds serialize as lowercase snake kind strings in the internal `type` tag (§15
// "M2–M3 test transport" — the dev-only loopback harness speaks these JSONL frames; T8 owns
// the transport, this crate only defines the wire model).

/// Protocol handshake presented on connect (§4.5 bridge name, §10 registration).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hello {
    pub bridge: String,
    pub proto_version: u32,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthOk {
    pub epoch: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthErr {
    pub reason: String,
}

/// Pull-on-connect bundle request, presenting the bridge name (§4.4/§4.5).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PullReq {
    pub bridge: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BundleOffer {
    pub bundle: Bundle,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BundleAck {
    pub bundle_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BundleReject {
    pub bundle_sha256: String,
    pub reason: String,
}

/// §4.4 bridge state wire strings — all-lowercase snake names; `waiting_for_secret` is the
/// §4.4 state name verbatim (a missing secret waits, never crash-loops), `crash_loop` parks
/// after backoff exhaustion. Matches the P4 badges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeState {
    Stopped,
    Starting,
    Ready,
    Draining,
    CrashLoop,
    WaitingForSecret,
    Unloaded,
}

/// §10 drift: a field name plus expected/actual REFERENCES (never secret values).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DriftReport {
    pub field: String,
    pub expected: String,
    pub actual: String,
}

/// §4.2 bridge-side telemetry: own CPU time, RSS, VRAM held + its source. Device-wide
/// counters deliberately live in the arbiter only (§9.3, P11).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TelemetrySample {
    pub own_cpu_s: f64,
    pub rss_bytes: u64,
    pub vram_held_mib: Option<f64>,
    pub vram_source: Option<String>,
}

/// Every status frame carries the running bundle hash + revisions (§4.4 integrity).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusFrame {
    pub bridge: String,
    pub bundle_sha256: String,
    pub config_rev: String,
    pub definition_rev: String,
    pub state: BridgeState,
    pub drift: Option<DriftReport>,
    pub telemetry: TelemetrySample,
    pub grant: Option<serde_json::Value>,
    pub ts: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogBatch {
    pub records: Vec<LogRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogAck {
    pub run_id: String,
    pub last_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Command {
    pub name: String,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandResult {
    pub ok: bool,
    pub detail: serde_json::Value,
}

/// §4.4 reconciliation states: wire strings `bridge_behind`, `bridge_ahead`, `in_sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeSync {
    BridgeBehind,
    BridgeAhead,
    InSync,
}

/// Reconciliation report carried in a frame; `bridge` holds the sync state of that bridge
/// (§4.4 `bridge_behind` / `bridge_ahead` / `in_sync` per engine).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Reconcile {
    pub bridge: BridgeSync,
}

/// JSONL frame envelope (serde internally tagged `type`), covering every frame kind. T8's
/// transport encodes/decodes through this envelope; there is no logic here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    Hello(Hello),
    AuthOk(AuthOk),
    AuthErr(AuthErr),
    PullReq(PullReq),
    BundleOffer(BundleOffer),
    BundleAck(BundleAck),
    BundleReject(BundleReject),
    StatusFrame(StatusFrame),
    LogBatch(LogBatch),
    LogAck(LogAck),
    Command(Command),
    CommandResult(CommandResult),
    Reconcile(Reconcile),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    /// a normal complete line
    Line,
    /// a `\r` rewrite of the same line — same seq (§6.1)
    Update,
    /// reader produced nothing for heartbeat_s (§6 gap marker)
    Gap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TsSource {
    Native,
    Ingest,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// One ingested log record (§6). `raw` is never rewritten; everything else is derived.
/// `definition_rev` is the canonical definition unit hash16 (see crate docs / P2/T1
/// decision). `update_idx` completes the §4.4 dedup key `(run_id, seq, update_idx)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogRecord {
    pub run_id: String,
    /// = the bridge name (§4.5)
    pub engine_id: String,
    pub config_rev: String,
    /// canonical definition unit revision: sha256(definition.toml ++ extract.toml)[:16]
    pub definition_rev: String,
    pub seq: u64,
    /// 0 for a physical line's first record; n for its n-th `\r` update sharing the same seq
    /// (§6.1). Dedup key is `(run_id, seq, update_idx)` (§4.4); omitted on the wire when 0.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub update_idx: u32,
    /// UTC RFC 3339, ms — assigned at ingest, never trusted alone for ordering (§6.2)
    pub ingest_ts: String,
    pub mono_ns: u64,
    pub kind: RecordKind,
    /// native timestamp if a rule matched it (§6.3)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts_native: Option<String>,
    /// "native" | "ingest" (§6.3/§6.4)
    pub ts_source: TsSource,
    pub level: String,
    pub raw: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub fields: serde_json::Map<String, serde_json::Value>,
    /// idle seconds, gap records only
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_s: Option<f64>,
}

/// history/index.jsonl line: run open (§5.1). `kind` distinguishes open/close.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunOpen {
    pub kind: &'static str, // "open"
    pub run_id: String,
    pub engine_id: String,
    pub config_rev: String,
    /// canonical definition unit revision: sha256(definition.toml ++ extract.toml)[:16]
    pub definition_rev: String,
    pub model_sha256: String,
    pub started_at: String,
    /// sha256 of the engine binary the bundle launched (path here in M0; sha is P2's job)
    pub engine_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunClose {
    pub kind: &'static str, // "close"
    pub run_id: String,
    pub engine_id: String,
    pub ended_at: String,
    pub exit_code: Option<i32>,
    pub crash_class: String, // "ok" | "signal" | "error_exit"
    /// content-addressed artifact (§5.3) — git stores only this hash
    pub artifact_sha256: String,
    pub records: u64,
}

/// One tool record — the single source every door renders (§12.5).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolRecord {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
    pub mutating: bool,
    pub cost_class: String,
    pub requires_role: String,
    pub example: String,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// UTC RFC 3339 with ms. Written by hand once, so no chrono anywhere in the tree.
pub fn now_utc() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let ms = d.subsec_millis();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, dd) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{dd:02}T{:02}:{:02}:{:02}.{ms:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// AGENTS.md rule (user-editable config files): strip ONE leading UTF-8 BOM (U+FEFF) when
/// READING such a file — single source for the CLI loaders (desired.toml / definition.toml /
/// extract.toml), the registry `config.get` door and the bridge `env_file` reader. Only the
/// LEADING BOM is removed; a BOM anywhere else in the text is data and is never stripped
/// (tool/model inputs keep their BOMs — this helper is for user-edited config files only).
pub fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// Howard Hinnant's civil_from_days (public domain).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Inverse of `civil_from_days` (Howard Hinnant, public domain) — test-only helper so
    /// assertions are independent of the implementation under test.
    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = y - if m <= 2 { 1 } else { 0 };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if m > 2 { m - 3 } else { m + 9 };
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    }

    fn digits(s: &str, range: &std::ops::Range<usize>) -> bool {
        s[range.clone()].bytes().all(|b| b.is_ascii_digit())
    }

    #[test]
    fn strip_utf8_bom_removes_only_one_leading_bom() {
        // the AGENTS.md user-config rule: ONE leading BOM is stripped on read …
        assert_eq!(strip_utf8_bom("\u{feff}KEY=VALUE\n"), "KEY=VALUE\n");
        assert_eq!(strip_utf8_bom("\u{feff}"), "");
        // … anything else is data and stays untouched
        assert_eq!(strip_utf8_bom("plain text"), "plain text");
        assert_eq!(strip_utf8_bom(""), "");
        assert_eq!(strip_utf8_bom("A\u{feff}B"), "A\u{feff}B", "mid-text BOM is data");
        assert_eq!(
            strip_utf8_bom("\u{feff}\u{feff}X"),
            "\u{feff}X",
            "only ONE leading BOM is removed"
        );
    }

    #[test]
    fn utc_now_shape_and_sanity_window() {
        let before_d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let before = before_d.as_secs() as i64;
        let before_ms = before_d.as_millis() as i64;
        let s = now_utc();
        let after_d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let after = after_d.as_secs() as i64;
        let after_ms = after_d.as_millis() as i64;

        // Exact RFC 3339 with ms shape: YYYY-MM-DDTHH:MM:SS.mmmZ (24 chars).
        assert_eq!(s.len(), 24, "{s}");
        assert_eq!(s.as_bytes()[4], b'-', "{s}");
        assert_eq!(s.as_bytes()[7], b'-', "{s}");
        assert_eq!(s.as_bytes()[10], b'T', "{s}");
        assert_eq!(s.as_bytes()[13], b':', "{s}");
        assert_eq!(s.as_bytes()[16], b':', "{s}");
        assert_eq!(s.as_bytes()[19], b'.', "{s}");
        assert_eq!(s.as_bytes()[23], b'Z', "{s}");
        for r in [0..4, 5..7, 8..10, 11..13, 14..16, 17..19, 20..23] {
            assert!(digits(&s, &r), "non-digit at {r:?} in {s}");
        }

        let y: i64 = s[0..4].parse().unwrap();
        let m: i64 = s[5..7].parse().unwrap();
        let d: i64 = s[8..10].parse().unwrap();
        let hh: i64 = s[11..13].parse().unwrap();
        let mm: i64 = s[14..16].parse().unwrap();
        let ss: i64 = s[17..19].parse().unwrap();
        let ms: i64 = s[20..23].parse().unwrap();

        assert!(y >= 2025 && y <= 2100, "year out of sanity window: {y}");
        assert!((1..=12).contains(&m), "month: {m}");
        assert!((1..=31).contains(&d), "day: {d}");
        assert!((0..=23).contains(&hh), "hour: {hh}");
        assert!((0..=59).contains(&mm), "minute: {mm}");
        assert!((0..=59).contains(&ss), "second: {ss}");
        assert!((0..=999).contains(&ms), "millis: {ms}");

        // The parsed fields reproduce the wall clock between the two probes — and the parsed
        // milliseconds are compared against the actual sub-millisecond wall-clock window.
        let secs = days_from_civil(y, m, d) * 86_400 + hh * 3600 + mm * 60 + ss;
        assert!(
            secs >= before && secs <= after,
            "now_utc={s} parsed epoch secs {secs} outside [{before}, {after}]"
        );
        let parsed_ms = secs * 1000 + ms;
        assert!(
            parsed_ms >= before_ms && parsed_ms <= after_ms,
            "now_utc={s} parsed epoch ms {parsed_ms} outside probe window [{before_ms}, {after_ms}]"
        );
    }

    #[test]
    fn civil_roundtrip_epoch_and_edge_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31)); // pre-epoch
        assert_eq!(civil_from_days(11016), (2000, 2, 29)); // leap day
        assert_eq!(civil_from_days(20816), (2026, 12, 29));
        for (y, m, d, known_days) in [
            (1969, 12, 31, -1),
            (1970, 1, 1, 0),
            (2000, 2, 29, 11016),
            (2026, 12, 29, 20816),
        ] {
            assert_eq!(days_from_civil(y, m, d), known_days);
            assert_eq!(civil_from_days(known_days), (y, m as u32, d as u32));
        }
    }

    #[test]
    fn sha_stable() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    const TEST_DEF_REV: &str = "0123456789abcdef";

    fn sample_policy() -> Policy {
        Policy {
            start_delay_s: 0.0,
            heartbeat_s: 1.5,
            max_line_bytes: 4096,
            max_log_bytes: 64 * 1024 * 1024,
            drain_timeout_s: 30.0,
            restart_backoff: RestartBackoff {
                initial_s: 1.0,
                max_s: 60.0,
                factor: 2.0,
                crash_loop_limit: 5,
            },
            apply: ApplyPolicy::OnRestart,
        }
    }

    fn sample_bundle() -> Bundle {
        Bundle {
            bridge: "unit-bridge".into(),
            definition: "unit-def".into(),
            definition_rev: TEST_DEF_REV.into(),
            config_rev: "0123456789abcdef".into(),
            launch: LaunchTemplate {
                exe: "{{ cfg.exe }}".into(),
                args: vec!["--serve".into(), "{{ each args }}".into()],
                cwd: "{{ cfg.cwd }}".into(),
                env_file: Some("{{ cfg.env_file }}".into()),
                user: Some("{{ cfg.user }}".into()),
                ulimits: vec![("nofile".into(), "65536".into())],
                pid_match: Some("unit-engine --serve".into()),
            },
            schema: json!({"args": [{"name": "--max-context", "type": "int"}]}),
            desired: json!({"bridge": "unit-bridge", "launch": {"argv": ["a", "b"]}}),
            extraction_spec: "[level.default]\nregex = 'x'\n".into(),
            model: ModelRef {
                name: "unit-model".into(),
                sha256: "deadbeef".into(),
                path: None,
            },
            policy: sample_policy(),
            capabilities: json!({"supports_load": true}),
            actions_toml: None,
            probe_toml: None,
            expected_rendered: json!({"exe": "/bin/true", "args": ["a", "b"], "cwd": "/tmp", "env": {"MODE": "safe"}}),
            grant: None,
        }
    }

    /// Second, independent construction (every field written literally, not cloned) with the
    /// same content as `sample_bundle` — proves serialization field order is stable.
    fn independently_constructed_bundle() -> Bundle {
        Bundle {
            bridge: "unit-bridge".into(),
            definition: "unit-def".into(),
            definition_rev: TEST_DEF_REV.into(),
            config_rev: "0123456789abcdef".into(),
            launch: LaunchTemplate {
                exe: "{{ cfg.exe }}".into(),
                args: vec!["--serve".into(), "{{ each args }}".into()],
                cwd: "{{ cfg.cwd }}".into(),
                env_file: Some("{{ cfg.env_file }}".into()),
                user: Some("{{ cfg.user }}".into()),
                ulimits: vec![("nofile".into(), "65536".into())],
                pid_match: Some("unit-engine --serve".into()),
            },
            schema: json!({"args": [{"name": "--max-context", "type": "int"}]}),
            desired: json!({"bridge": "unit-bridge", "launch": {"argv": ["a", "b"]}}),
            extraction_spec: "[level.default]\nregex = 'x'\n".into(),
            model: ModelRef {
                name: "unit-model".into(),
                sha256: "deadbeef".into(),
                path: None,
            },
            policy: sample_policy(),
            capabilities: json!({"supports_load": true}),
            actions_toml: None,
            probe_toml: None,
            expected_rendered: json!({"exe": "/bin/true", "args": ["a", "b"], "cwd": "/tmp", "env": {"MODE": "safe"}}),
            grant: None,
        }
    }

    #[test]
    fn bundle_content_sha256_stable_and_sensitive_to_launch_desired_and_spec() {
        let b = sample_bundle();
        let base = b.content_sha256();
        assert_eq!(base.len(), 64);
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
        // identical content ⇒ identical hash
        assert_eq!(b.clone().content_sha256(), base);

        // launch template mutation (exe template)
        let mut launch_changed = b.clone();
        launch_changed.launch.exe = "{{ cfg.other }}".into();
        assert_ne!(launch_changed.content_sha256(), base);
        // launch args template mutation
        let mut args_changed = b.clone();
        args_changed.launch.args.push("{{ each extra }}".into());
        assert_ne!(args_changed.content_sha256(), base);

        // desired config mutation changes the content hash
        let mut desired_changed = b.clone();
        desired_changed.desired = json!({"bridge": "unit-bridge", "launch": {"argv": ["a", "c"]}});
        assert_ne!(desired_changed.content_sha256(), base);

        // extraction spec mutation changes the content hash
        let mut spec_changed = b.clone();
        spec_changed.extraction_spec.push_str("\n# changed rule\n");
        assert_ne!(spec_changed.content_sha256(), base);

        // policy mutation also participates
        let mut policy_changed = b.clone();
        policy_changed.policy.heartbeat_s = 2.5;
        assert_ne!(policy_changed.content_sha256(), base);
    }

    #[test]
    fn bundle_content_sha256_field_order_stable_two_constructions() {
        let a = sample_bundle();
        let b = independently_constructed_bundle();
        assert_eq!(a, b, "two constructions must carry identical content");
        assert_eq!(
            serde_json::to_vec(&a).unwrap(),
            serde_json::to_vec(&b).unwrap(),
            "serialized bytes / field order must be identical across constructions"
        );
        assert_eq!(a.content_sha256(), b.content_sha256());
        assert_eq!(a.content_sha256(), a.clone().content_sha256());

        // JSON object key insertion order must not affect serialized bytes/hash: serde_json's
        // Map is a BTreeMap by default (no preserve_order feature), so reverse insertion order
        // still canonicalizes to sorted keys.
        let mut desired_map = serde_json::Map::new();
        desired_map.insert("launch".into(), json!({"argv": ["a", "b"]}));
        desired_map.insert("bridge".into(), json!("unit-bridge"));
        let mut c = independently_constructed_bundle();
        c.desired = serde_json::Value::Object(desired_map);
        assert_eq!(a.desired, c.desired, "same object content despite reversed insertion order");
        assert_eq!(
            serde_json::to_vec(&a).unwrap(),
            serde_json::to_vec(&c).unwrap(),
            "JSON map order canonicalizes regardless of construction order"
        );
        assert_eq!(a.content_sha256(), c.content_sha256());
    }

    fn base_record() -> LogRecord {
        LogRecord {
            run_id: "unit-run".into(),
            engine_id: "unit-bridge".into(),
            config_rev: "0123456789abcdef".into(),
            definition_rev: TEST_DEF_REV.into(),
            seq: 1,
            update_idx: 0,
            ingest_ts: "2026-12-29T00:00:00.000Z".into(),
            mono_ns: 1,
            kind: RecordKind::Line,
            ts_native: None,
            ts_source: TsSource::Ingest,
            level: "info".into(),
            raw: "raw line".into(),
            event: None,
            fields: serde_json::Map::new(),
            idle_s: None,
        }
    }

    #[test]
    fn log_record_serde_omits_empty_options_and_lowercases_enums() {
        let v = serde_json::to_value(base_record()).unwrap();
        let obj = v.as_object().unwrap();
        assert!(!obj.contains_key("ts_native"), "omitted Option leaked: {v}");
        assert!(!obj.contains_key("event"), "omitted Option leaked: {v}");
        assert!(!obj.contains_key("idle_s"), "omitted Option leaked: {v}");
        assert!(!obj.contains_key("fields"), "empty fields leaked: {v}");
        assert!(!obj.contains_key("update_idx"), "update_idx 0 leaked: {v}");
        assert_eq!(obj["kind"], json!("line"));
        assert_eq!(obj["ts_source"], json!("ingest"));
        assert_eq!(obj["definition_rev"], json!(TEST_DEF_REV));
        assert!(obj["definition_rev"].is_string(), "definition_rev must be a hash16 string: {v}");

        for (kind, expected) in [
            (RecordKind::Line, "line"),
            (RecordKind::Update, "update"),
            (RecordKind::Gap, "gap"),
        ] {
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{expected}\"")
            );
        }
        for (src, expected) in [(TsSource::Native, "native"), (TsSource::Ingest, "ingest")] {
            assert_eq!(
                serde_json::to_string(&src).unwrap(),
                format!("\"{expected}\"")
            );
        }

        // Present options / fields serialize and survive a roundtrip.
        let mut full = base_record();
        full.kind = RecordKind::Gap;
        full.ts_source = TsSource::Native;
        full.ts_native = Some("2026-10-07T21:43:08Z".into());
        full.event = Some("oom".into());
        full.idle_s = Some(1.2);
        full.fields.insert("seconds".into(), json!(1.8));
        let s = serde_json::to_string(&full).unwrap();
        let back: LogRecord = serde_json::from_str(&s).unwrap();
        assert_eq!(back.kind, RecordKind::Gap);
        assert_eq!(back.ts_source, TsSource::Native);
        assert_eq!(back.ts_native.as_deref(), Some("2026-10-07T21:43:08Z"));
        assert_eq!(back.event.as_deref(), Some("oom"));
        assert_eq!(back.idle_s, Some(1.2));
        assert_eq!(back.fields["seconds"], json!(1.8));
        assert_eq!(back.definition_rev, TEST_DEF_REV);
        // omitted options deserialize back to None (not required keys)
        let sparse = serde_json::to_string(&base_record()).unwrap();
        let back_sparse: LogRecord = serde_json::from_str(&sparse).unwrap();
        assert!(back_sparse.ts_native.is_none() && back_sparse.event.is_none() && back_sparse.idle_s.is_none());
        assert!(back_sparse.fields.is_empty());
        assert_eq!(back_sparse.update_idx, 0, "missing update_idx defaults to 0");
    }

    #[test]
    fn log_record_update_idx_omitted_at_zero_and_roundtrips_when_nonzero() {
        let first = base_record();
        let v = serde_json::to_value(&first).unwrap();
        assert!(!v.as_object().unwrap().contains_key("update_idx"), "{v}");

        let mut update = base_record();
        update.kind = RecordKind::Update;
        update.seq = 7;
        update.update_idx = 2;
        let s = serde_json::to_string(&update).unwrap();
        assert!(s.contains("\"update_idx\":2"), "{s}");
        let back: LogRecord = serde_json::from_str(&s).unwrap();
        assert_eq!(back.update_idx, 2);
        assert_eq!(back.seq, 7);
        assert_eq!(back.kind, RecordKind::Update);
        assert_eq!(back.definition_rev, TEST_DEF_REV);
        // two constructions of the same record serialize identically (field order stable)
        assert_eq!(s, serde_json::to_string(&update.clone()).unwrap());
    }

    #[test]
    fn wire_enums_use_plan_4_4_lowercase_names() {
        for (state, wire) in [
            (BridgeState::Stopped, "stopped"),
            (BridgeState::Starting, "starting"),
            (BridgeState::Ready, "ready"),
            (BridgeState::Draining, "draining"),
            (BridgeState::CrashLoop, "crash_loop"),
            (BridgeState::WaitingForSecret, "waiting_for_secret"),
            (BridgeState::Unloaded, "unloaded"),
        ] {
            assert_eq!(serde_json::to_string(&state).unwrap(), format!("\"{wire}\""));
            let back: BridgeState = serde_json::from_str(&format!("\"{wire}\"")).unwrap();
            assert_eq!(back, state);
        }
        for (policy, wire) in [
            (ApplyPolicy::Hot, "hot"),
            (ApplyPolicy::OnRestart, "on_restart"),
            (ApplyPolicy::Manual, "manual"),
        ] {
            assert_eq!(serde_json::to_string(&policy).unwrap(), format!("\"{wire}\""));
            let back: ApplyPolicy = serde_json::from_str(&format!("\"{wire}\"")).unwrap();
            assert_eq!(back, policy);
        }
        for (sync, wire) in [
            (BridgeSync::BridgeBehind, "bridge_behind"),
            (BridgeSync::BridgeAhead, "bridge_ahead"),
            (BridgeSync::InSync, "in_sync"),
        ] {
            assert_eq!(serde_json::to_string(&sync).unwrap(), format!("\"{wire}\""));
            let back: BridgeSync = serde_json::from_str(&format!("\"{wire}\"")).unwrap();
            assert_eq!(back, sync);
        }
    }

    #[test]
    fn bundle_content_sha256_covers_grant_actions_probe_and_all_bundle_fields() {
        let b = sample_bundle();
        let base = b.content_sha256();

        // grant: None vs Some, and the chosen Some value participates
        let mut grant_some = b.clone();
        grant_some.grant = Some(json!({"gpu": 0, "cores": [1, 2], "epoch": 7}));
        assert_ne!(grant_some.content_sha256(), base, "grant Some vs None must change hash");
        let mut grant_none = grant_some.clone();
        grant_none.grant = None;
        assert_eq!(grant_none.content_sha256(), base, "grant None returns to the base hash");
        assert_hash_mutation_changes(&grant_some, &grant_some.content_sha256(), "grant value", |x| {
            x.grant = Some(json!({"gpu": 1, "cores": [1, 2], "epoch": 7}));
        });

        // actions_toml: Some vs None and raw bytes content sensitivity
        let mut actions = b.clone();
        actions.actions_toml = Some("[load]\nkind = \"reload\"\n".into());
        assert_ne!(actions.content_sha256(), base, "actions_toml Some vs None must change hash");
        let actions_reload = actions.content_sha256();
        actions.actions_toml = Some("[load]\nkind = \"signal\"\n".into());
        assert_ne!(actions.content_sha256(), actions_reload, "actions_toml value must change hash");
        actions.actions_toml = None;
        assert_eq!(actions.content_sha256(), base, "actions_toml None returns to the base hash");

        // probe_toml: Some vs None
        let mut probe = b.clone();
        probe.probe_toml = Some("[health]\nregex = 'ok'\n".into());
        assert_ne!(probe.content_sha256(), base, "probe_toml Some vs None must change hash");
        probe.probe_toml = None;
        assert_eq!(probe.content_sha256(), base, "probe_toml None returns to the base hash");

        // launch template fields beyond exe/args (cwd/env_file/user/ulimits/pid_match)
        assert_hash_mutation_changes(&b, &base, "launch.cwd", |x| x.launch.cwd = "{{ cfg.other_cwd }}".into());
        assert_hash_mutation_changes(&b, &base, "launch.env_file", |x| x.launch.env_file = None);
        assert_hash_mutation_changes(&b, &base, "launch.user", |x| x.launch.user = None);
        assert_hash_mutation_changes(&b, &base, "launch.ulimits", |x| {
            x.launch.ulimits.push(("nproc".into(), "4096".into()));
        });
        assert_hash_mutation_changes(&b, &base, "launch.pid_match", |x| x.launch.pid_match = None);

        // schema / desired / extraction / model / capabilities / expected_rendered
        assert_hash_mutation_changes(&b, &base, "schema", |x| x.schema = json!({"args": []}));
        assert_hash_mutation_changes(&b, &base, "model.path", |x| x.model.path = Some("/models/x".into()));
        assert_hash_mutation_changes(&b, &base, "model.sha256", |x| x.model.sha256 = "feedface".into());
        assert_hash_mutation_changes(&b, &base, "capabilities", |x| {
            x.capabilities = json!({"supports_load": false});
        });
        assert_hash_mutation_changes(&b, &base, "expected_rendered", |x| {
            x.expected_rendered = json!({"exe": "/bin/true", "args": ["z"], "cwd": "/tmp", "env": {}});
        });

        // identity/revision fields all participate too
        assert_hash_mutation_changes(&b, &base, "bridge", |x| x.bridge = "unit-bridge-2".into());
        assert_hash_mutation_changes(&b, &base, "definition", |x| x.definition = "unit-def-2".into());
        assert_hash_mutation_changes(&b, &base, "definition_rev", |x| x.definition_rev = "fedcba9876543210".into());
        assert_hash_mutation_changes(&b, &base, "config_rev", |x| x.config_rev = "fedcba9876543210".into());

        // policy: every field incl. restart_backoff + apply
        assert_hash_mutation_changes(&b, &base, "policy.apply", |x| x.policy.apply = ApplyPolicy::Manual);
        assert_hash_mutation_changes(&b, &base, "policy.start_delay_s", |x| x.policy.start_delay_s = 9.5);
        assert_hash_mutation_changes(&b, &base, "policy.max_line_bytes", |x| x.policy.max_line_bytes = 8192);
        assert_hash_mutation_changes(&b, &base, "policy.max_log_bytes", |x| {
            x.policy.max_log_bytes = 128 * 1024 * 1024;
        });
        assert_hash_mutation_changes(&b, &base, "policy.drain_timeout_s", |x| x.policy.drain_timeout_s = 60.0);
        assert_hash_mutation_changes(&b, &base, "policy.restart_backoff.initial_s", |x| {
            x.policy.restart_backoff.initial_s = 2.5;
        });
        assert_hash_mutation_changes(&b, &base, "policy.restart_backoff.max_s", |x| {
            x.policy.restart_backoff.max_s = 120.0;
        });
        assert_hash_mutation_changes(&b, &base, "policy.restart_backoff.factor", |x| {
            x.policy.restart_backoff.factor = 3.0;
        });
        assert_hash_mutation_changes(&b, &base, "policy.restart_backoff.crash_loop_limit", |x| {
            x.policy.restart_backoff.crash_loop_limit = 9;
        });
    }

    #[test]
    fn bundle_wire_shape_has_no_pre_rendered_key_after_t2_retirement() {
        let v = serde_json::to_value(sample_bundle()).unwrap();
        let obj = v.as_object().unwrap();
        assert!(
            !obj.contains_key("pre_rendered"),
            "Bundle v2 after T2 must not carry retired pre_rendered: {v}"
        );
        assert_eq!(v["launch"]["exe"], json!("{{ cfg.exe }}"));
        assert_eq!(v["launch"]["args"], json!(["--serve", "{{ each args }}"]));
    }

    #[test]
    fn log_record_gap_never_carries_update_idx_and_definition_rev_is_string() {
        let mut gap = base_record();
        gap.kind = RecordKind::Gap;
        gap.raw.clear();
        gap.level = "gap".into();
        gap.idle_s = Some(1.4);
        gap.update_idx = 0;
        let v = serde_json::to_value(&gap).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(v["kind"], json!("gap"));
        assert!(
            !obj.contains_key("update_idx"),
            "gap record must omit update_idx 0: {v}"
        );
        let s = serde_json::to_string(&gap).unwrap();
        assert!(!s.contains("update_idx"), "gap wire record must have no update_idx key: {s}");
        assert_eq!(v["definition_rev"], json!(TEST_DEF_REV));
        assert!(v["definition_rev"].is_string(), "definition_rev must be a hash16 string: {v}");
        let back: LogRecord = serde_json::from_str(&s).unwrap();
        assert_eq!(back.kind, RecordKind::Gap);
        assert_eq!(back.update_idx, 0, "missing update_idx deserializes to 0");
        assert_eq!(back.definition_rev, TEST_DEF_REV, "definition_rev string roundtrips");
        assert_eq!(back.idle_s, Some(1.4));
    }

    #[test]
    fn wire_enums_reject_kebab_camel_capitalized_and_misspelled_spellings() {
        // PLAN §4.4 wire names are verbatim snake_case/lowercase; kebab/camel/Capitalized and
        // typo variants must NOT deserialize, so a rename to another convention fails loudly.
        for bad in [
            "stopped_x", "Stopped", "starting-state", "ready!", "Draining", "draining_out",
            "crash-loop", "crashLoop", "CrashLoop", "waiting-for-secret", "waitingForSecret",
            "WaitingForSecret", "waiting_for_secret ", "unloaded_x", "Unloaded",
        ] {
            assert!(
                serde_json::from_str::<BridgeState>(&format!("\"{bad}\"")).is_err(),
                "BridgeState must reject non-PLAN wire spelling {bad:?}"
            );
        }
        for bad in ["hot!", "Hot", "on-restart", "OnRestart", "onrestart", "ON_RESTART", "Manual"] {
            assert!(
                serde_json::from_str::<ApplyPolicy>(&format!("\"{bad}\"")).is_err(),
                "ApplyPolicy must reject non-PLAN wire spelling {bad:?}"
            );
        }
        for bad in [
            "bridge-behind", "bridgeBehind", "BridgeBehind", "bridgebehind",
            "bridge-ahead", "BridgeAhead", "in-sync", "inSync", "InSync", "insync",
        ] {
            assert!(
                serde_json::from_str::<BridgeSync>(&format!("\"{bad}\"")).is_err(),
                "BridgeSync must reject non-PLAN wire spelling {bad:?}"
            );
        }
        for bad in ["Line", "LINE", "Update", "UPDATE", "Gap", "GAP", "lines"] {
            assert!(
                serde_json::from_str::<RecordKind>(&format!("\"{bad}\"")).is_err(),
                "RecordKind must reject non-PLAN wire spelling {bad:?}"
            );
        }
        for bad in ["Native", "NATIVE", "Ingest", "INGEST", "native-ts", "ingest_ts"] {
            assert!(
                serde_json::from_str::<TsSource>(&format!("\"{bad}\"")).is_err(),
                "TsSource must reject non-PLAN wire spelling {bad:?}"
            );
        }
    }

    fn sample_record(seq: u64, update_idx: u32) -> LogRecord {
        let mut r = base_record();
        r.seq = seq;
        r.update_idx = update_idx;
        r
    }

    fn assert_hash_mutation_changes(
        b: &Bundle,
        base: &str,
        label: &str,
        mutate: impl FnOnce(&mut Bundle),
    ) {
        let mut m = b.clone();
        mutate(&mut m);
        assert_ne!(m.content_sha256(), base, "{label} must change content_sha256");
    }

    fn sample_frames() -> Vec<(Frame, &'static str)> {
        vec![
            (
                Frame::Hello(Hello {
                    bridge: "unit-bridge".into(),
                    proto_version: 2,
                    token: "tok".into(),
                }),
                "hello",
            ),
            (Frame::AuthOk(AuthOk { epoch: Some(7) }), "auth_ok"),
            (Frame::AuthOk(AuthOk { epoch: None }), "auth_ok"),
            (
                Frame::AuthErr(AuthErr {
                    reason: "bad token".into(),
                }),
                "auth_err",
            ),
            (
                Frame::PullReq(PullReq {
                    bridge: "unit-bridge".into(),
                }),
                "pull_req",
            ),
            (
                Frame::BundleOffer(BundleOffer {
                    bundle: sample_bundle(),
                }),
                "bundle_offer",
            ),
            (
                Frame::BundleAck(BundleAck {
                    bundle_sha256: "abc".into(),
                }),
                "bundle_ack",
            ),
            (
                Frame::BundleReject(BundleReject {
                    bundle_sha256: "abc".into(),
                    reason: "bad schema".into(),
                }),
                "bundle_reject",
            ),
            (
                Frame::StatusFrame(StatusFrame {
                    bridge: "unit-bridge".into(),
                    bundle_sha256: "abc".into(),
                    config_rev: "0123456789abcdef".into(),
                    definition_rev: TEST_DEF_REV.into(),
                    state: BridgeState::WaitingForSecret,
                    drift: Some(DriftReport {
                        field: "launch.args".into(),
                        expected: "{{ cfg.args }}".into(),
                        actual: "secret:unit_key".into(),
                    }),
                    telemetry: TelemetrySample {
                        own_cpu_s: 1.5,
                        rss_bytes: 1024,
                        vram_held_mib: Some(512.0),
                        vram_source: Some("nvml".into()),
                    },
                    grant: Some(json!({"gpu": 0})),
                    ts: "2026-12-29T00:00:00.000Z".into(),
                }),
                "status_frame",
            ),
            (
                Frame::LogBatch(LogBatch {
                    records: vec![sample_record(1, 0), sample_record(1, 1)],
                }),
                "log_batch",
            ),
            (
                Frame::LogAck(LogAck {
                    run_id: "unit-run".into(),
                    last_seq: 1,
                }),
                "log_ack",
            ),
            (
                Frame::Command(Command {
                    name: "load".into(),
                    args: json!({"force": true}),
                }),
                "command",
            ),
            (
                Frame::CommandResult(CommandResult {
                    ok: true,
                    detail: json!({"applied": true}),
                }),
                "command_result",
            ),
            (
                Frame::Reconcile(Reconcile {
                    bridge: BridgeSync::BridgeBehind,
                }),
                "reconcile",
            ),
        ]
    }

    #[test]
    fn frame_envelopes_roundtrip_every_kind_with_lowercase_type_tag() {
        let frames = sample_frames();
        assert_eq!(frames.len(), 14, "13 frame kinds, AuthOk covered both epoch Some/None");
        let mut seen_tags: Vec<&str> = Vec::new();
        for (frame, tag) in frames {
            if !seen_tags.contains(&tag) {
                seen_tags.push(tag);
            }
            let json_str = serde_json::to_string(&frame).unwrap();
            let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
            assert_eq!(v["type"], json!(tag), "frame type tag: {json_str}");
            // exact raw bytes pin: the type tag must serialize as `"type":"<tag>"` verbatim.
            assert!(
                json_str.contains(&format!("\"type\":\"{tag}\"")),
                "raw JSON must carry exact type tag bytes `\"type\":\"{tag}\"`: {json_str}"
            );
            assert!(
                tag.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "type tag must be a lowercase kind string: {tag}"
            );
            let back: Frame = serde_json::from_str(&json_str).unwrap();
            assert_eq!(back, frame, "roundtrip mismatch for {tag}: {json_str}");
            assert_eq!(serde_json::to_string(&back).unwrap(), json_str);
        }
        seen_tags.sort_unstable();
        let mut expected_tags = vec![
            "hello", "auth_ok", "auth_err", "pull_req", "bundle_offer", "bundle_ack",
            "bundle_reject", "status_frame", "log_batch", "log_ack", "command",
            "command_result", "reconcile",
        ];
        expected_tags.sort_unstable();
        assert_eq!(seen_tags, expected_tags, "all 13 frame kinds covered");
    }

    #[test]
    fn frame_envelope_wrong_type_payloads_fail_cleanly_for_every_kind() {
        // Negative serde coverage for each of the 13 variants: wrong scalar types or missing
        // required fields. Deserialization must return Err, never panic or silently pick a
        // different variant. `status_frame` is checked both with an incomplete payload and
        // explicitly with a fully valid BundleOffer payload retagged as status_frame (the
        // W1 required example).
        let negatives: [(&str, serde_json::Value); 13] = [
            (
                "hello",
                json!({"type": "hello", "bridge": 123, "proto_version": "two", "token": false}),
            ),
            ("auth_ok", json!({"type": "auth_ok", "epoch": "not-a-u64"})),
            ("auth_err", json!({"type": "auth_err", "reason": ["bad"]})),
            ("pull_req", json!({"type": "pull_req", "bridge": false})),
            ("bundle_offer", json!({"type": "bundle_offer", "bundle": "not-a-bundle"})),
            ("bundle_ack", json!({"type": "bundle_ack", "bundle_sha256": 42})),
            (
                "bundle_reject",
                json!({"type": "bundle_reject", "bundle_sha256": 42, "reason": []}),
            ),
            (
                "status_frame",
                json!({"type": "status_frame", "bridge": "unit-bridge", "state": "ready"}),
            ),
            ("log_batch", json!({"type": "log_batch", "records": [{"run_id": "r"}]})),
            ("log_ack", json!({"type": "log_ack", "run_id": 123, "last_seq": "one"})),
            ("command", json!({"type": "command", "name": false, "args": null})),
            ("command_result", json!({"type": "command_result", "ok": "true", "detail": null})),
            ("reconcile", json!({"type": "reconcile", "bridge": "unit-bridge"})),
        ];
        for (tag, payload) in negatives {
            let raw = serde_json::to_string(&payload).unwrap();
            let res = serde_json::from_str::<Frame>(&raw);
            assert!(
                res.is_err(),
                "wrong-type payload for `{tag}` silently deserialized instead of erroring: {raw} -> {:?}",
                res
            );
        }

        // W1 explicit example: a complete BundleOffer frame JSON retagged `status_frame` must
        // fail (missing StatusFrame required fields), not silently become another variant.
        let offer_raw = serde_json::to_string(&Frame::BundleOffer(BundleOffer {
            bundle: sample_bundle(),
        }))
        .unwrap();
        let mut offer_obj: serde_json::Value = serde_json::from_str(&offer_raw).unwrap();
        offer_obj.as_object_mut().unwrap().insert("type".into(), json!("status_frame"));
        let retagged = serde_json::to_string(&offer_obj).unwrap();
        let parsed = serde_json::from_str::<Frame>(&retagged);
        assert!(
            parsed.is_err(),
            "BundleOffer payload parsed as status_frame must error: {retagged} -> {:?}",
            parsed
        );
        let err_text = parsed.unwrap_err().to_string();
        assert!(!err_text.is_empty(), "deserialize error must carry a diagnostic");

        // Unknown / mis-spelled / missing tags and malformed JSON fail cleanly too.
        for raw in [
            r#"{"type":"unknown_frame"}"#,
            r#"{"type":"StatusFrame","bridge":"b"}"#,
            r#"{"type":"status-frame","bridge":"b"}"#,
            r#"{"type":"bundle-offer","bundle":{}}"#,
            r#"{"type":"AuthOk","epoch":7}"#,
            r#"{"bridge":"unit-bridge","proto_version":2,"token":"tok"}"#,
            r#""#,
            r#"not-json"#,
        ] {
            assert!(
                serde_json::from_str::<Frame>(raw).is_err(),
                "bad frame envelope must fail cleanly: {raw}"
            );
        }
    }

    /// W1 adversarial probe (current gap, #[ignore] so the passing gate stays honest): the
    /// frame structs are permissive serde structs — no `deny_unknown_fields`, and missing
    /// `Option` fields default to `None`. So a foreign frame payload retagged under some
    /// targets (auth_ok accepts any object; auth_err accepts bundle_reject's reason;
    /// pull_req accepts hello/status_frame/reconcile's bridge string; bundle_ack accepts
    /// bundle_reject/status_frame's bundle_sha256) silently deserializes instead of failing.
    /// A strict wire decoder would reject every foreign payload via `deny_unknown_fields`
    /// (and AuthOk's `epoch` presence pin). This probe asserts that strict behavior; running
    /// it with `--ignored` fails and lists every silently accepted pair (repro command:
    /// `cargo test -p lem-proto frame_envelope_probe_foreign_payloads -- --ignored --nocapture`).
    #[test]
    #[ignore = "W1 probe: wrong-type/foreign payloads silently accepted under lenient targets (no deny_unknown_fields + missing Option fields default None); strict cross-type rejection gap"]
    fn frame_envelope_probe_foreign_payloads_must_fail_under_every_target_tag() {
        let frames = sample_frames();
        let mut target_tags: Vec<&str> = frames.iter().map(|(_, tag)| *tag).collect();
        target_tags.sort_unstable();
        target_tags.dedup();
        let mut accepted: Vec<(String, String, String)> = Vec::new();
        for (src, src_tag) in &frames {
            let raw = serde_json::to_string(src).unwrap();
            for target_tag in &target_tags {
                if src_tag == target_tag {
                    continue;
                }
                let mut obj: serde_json::Value = serde_json::from_str(&raw).unwrap();
                obj.as_object_mut().unwrap().insert("type".into(), json!(*target_tag));
                let candidate = serde_json::to_string(&obj).unwrap();
                if serde_json::from_str::<Frame>(&candidate).is_ok() {
                    accepted.push((src_tag.to_string(), target_tag.to_string(), candidate));
                }
            }
        }
        assert!(
            accepted.is_empty(),
            "foreign payloads silently accepted under other type tags (expected strict rejection): {accepted:#?}"
        );
    }
}
