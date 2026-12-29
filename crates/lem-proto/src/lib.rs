//! lem-proto — shared wire types, zero logic (§19). The only thing bridge and server share.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The unit that travels server → bridge (§4.4). In M0 it is written straight to the bridge's
/// state dir by the dev harness — that is the whole point of the spike: bridge behaviour is
/// determined by this file alone, not by the store or a live server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Bundle {
    /// the operator-chosen bridge name — identity and address (§4.5)
    pub bridge: String,
    pub definition: String,
    pub definition_rev: u32,
    /// revision id of the desired config this bundle was rendered from (§5)
    pub config_rev: String,
    pub model: String,
    pub model_sha256: String,
    /// fully rendered launch (§4.3): template substitution already done by the harness;
    /// secret VALUES never appear — only `secret:<name>` references (§4.4)
    pub exe: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: std::collections::BTreeMap<String, String>,
    /// the extraction spec, carried inline so the bridge never needs the store (§4.2)
    pub extraction_spec: String,
    pub start_delay_s: f64,
    pub heartbeat_s: f64,
    pub max_line_bytes: usize,
}

impl Bundle {
    /// content hash reported in every status frame (§4.4 "integrity")
    pub fn content_sha256(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }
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

/// One ingested log record (§6). `raw` is never rewritten; everything else is derived.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRecord {
    pub run_id: String,
    /// = the bridge name (§4.5)
    pub engine_id: String,
    pub config_rev: String,
    pub definition_rev: u32,
    pub seq: u64,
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
    pub definition_rev: u32,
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
    #[test]
    fn utc_now_shape_and_sanity() {
        let s = now_utc();
        assert!(s.ends_with('Z') && s.len() == 24, "{s}");
        assert!(&s[0..4] >= "2025");
    }
    #[test]
    fn civil_roundtrip_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2000-01-01 is day 10957
        assert_eq!(civil_from_days(10957), (2000, 1, 1));
    }
    #[test]
    fn sha_stable() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
