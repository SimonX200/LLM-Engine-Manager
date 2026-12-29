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

    fn sample_bundle() -> Bundle {
        let mut env = std::collections::BTreeMap::new();
        env.insert("MODE".into(), "safe".into());
        Bundle {
            bridge: "unit-bridge".into(),
            definition: "unit-def".into(),
            definition_rev: 1,
            config_rev: "0123456789abcdef".into(),
            model: "unit-model".into(),
            model_sha256: "deadbeef".into(),
            exe: "/bin/true".into(),
            args: vec!["a".into(), "b".into()],
            cwd: "/tmp".into(),
            env,
            extraction_spec: "[level.default]\nregex = 'x'\n".into(),
            start_delay_s: 0.0,
            heartbeat_s: 1.5,
            max_line_bytes: 4096,
        }
    }

    #[test]
    fn bundle_content_sha256_stable_and_sensitive_to_env_and_spec() {
        let b = sample_bundle();
        let base = b.content_sha256();
        assert_eq!(base.len(), 64);
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
        // identical content ⇒ identical hash
        assert_eq!(b.clone().content_sha256(), base);

        // env mutation changes the content hash
        let mut env_changed = b.clone();
        env_changed.env.insert("SECRET_REF".into(), "secret:unit_key".into());
        assert_ne!(env_changed.content_sha256(), base);

        // extraction spec mutation changes the content hash
        let mut spec_changed = b.clone();
        spec_changed.extraction_spec.push_str("\n# changed rule\n");
        assert_ne!(spec_changed.content_sha256(), base);

        // changing an env VALUE (same key) also changes it
        let mut env_value_changed = b.clone();
        env_value_changed.env.insert("MODE".into(), "fast".into());
        assert_ne!(env_value_changed.content_sha256(), base);
    }

    fn base_record() -> LogRecord {
        LogRecord {
            run_id: "unit-run".into(),
            engine_id: "unit-bridge".into(),
            config_rev: "0123456789abcdef".into(),
            definition_rev: 1,
            seq: 1,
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
        assert_eq!(obj["kind"], json!("line"));
        assert_eq!(obj["ts_source"], json!("ingest"));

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
        // omitted options deserialize back to None (not required keys)
        let sparse = serde_json::to_string(&base_record()).unwrap();
        let back_sparse: LogRecord = serde_json::from_str(&sparse).unwrap();
        assert!(back_sparse.ts_native.is_none() && back_sparse.event.is_none() && back_sparse.idle_s.is_none());
        assert!(back_sparse.fields.is_empty());
    }
}
