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
#[path = "internal_tests/civil.rs"]
mod internal_tests;
