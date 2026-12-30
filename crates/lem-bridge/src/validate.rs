//! Validate-before-apply (§4.4): a bundle must be checked against its definition schema and
//! policy limits BEFORE anything is persisted/applied. Reports are structured
//! `{ path, code, message }` — this is the content `BundleReject.reason` will carry in T8;
//! `join_reports` produces the interim joined string.
//!
//! Checks:
//! - bridge name via the single-sourced §4.5 `lem_proto::validate_bridge_name`
//! - schema self-consistency: every entry has a valid `type`; enum `values` non-empty; `min<=max`
//! - desired config keys ⊆ schema keys; required keys present (SECTION-accurate: a top-level
//!   key never satisfies a required args/env/request entry); types/min/max/enum honored; schema
//!   `default`s validated against their own entry. `desired` must be the JSON-object form
//!   (build_bundle serializes it); TOML text is rejected as `desired.decode`.
//! - reserved flat launch-view keys (`exe/cwd/args/env_file/user`, injected by build_bundle when
//!   the definition carries `[launch]` templates) are accepted with their concrete types
//!   (string/string/list/string/string) when the schema does not declare them.
//! - policy: every float finite, floors AND ceilings (§4.4/§6), backoff sane.
//! - shapes: model.sha256 64 hex, revisions 16 hex, actions/probe TOML-parseable,
//!   ulimits value-shaped, pid_match non-blank; `secret:`/`env_file:` refs lexically contained.
//! - dry-run render of the launch templates (catches missing cfg keys/defaults, each-type errors,
//!   empty rendered exe BEFORE apply; process-env lookups optional via `ValidateOpts`).
//! - template legality of exe/args/cwd/env_file/user via the §11 parser (`render::validate_template`)
//! - extraction_spec parses via the existing `parse_spec`
//! - launch exe non-empty; policy sanity; model.name non-empty.

use crate::render::{validate_template, TemplateContext};
use crate::spec_check;
use lem_proto::{validate_bridge_name, Bundle};
use serde_json::Value;

/// Structured validation report (`path`, `code`, `message`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationReport {
    pub path: String,
    pub code: String,
    pub message: String,
}

impl ValidationReport {
    pub fn new(path: impl Into<String>, code: impl Into<String>, message: impl Into<String>) -> Self {
        ValidationReport {
            path: path.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ValidationReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}: {}", self.path, self.code, self.message)
    }
}

/// Interim join for `BundleReject.reason` (T8 will carry the structured list).
pub fn join_reports(reports: &[ValidationReport]) -> String {
    reports
        .iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Policy sanity limits. `Default` is the §4.4/P2 floor; ceilings bound absurd/DoS values
/// (review B2: non-finite or unbounded policy floats must never reach persist or spawn).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolicyLimits {
    pub min_heartbeat_s: f64,
    pub min_max_line_bytes: usize,
    pub min_drain_timeout_s: f64,
    pub min_backoff_factor: f64,
    /// §6 line cap upper bound — an `inf`-saturated usize must not disable truncation.
    pub max_max_line_bytes: usize,
    /// §4.4 WAL/rotation budget lower bound (a 0-byte log budget is a silent data-loss switch).
    pub min_max_log_bytes: u64,
    /// CEILINGS (round-2 review MAJOR-1): finite-but-unbounded floats pass `is_finite` and then
    /// panic `Duration::from_secs_f64` at spawn (or sleep for centuries). Every duration field
    /// gets a wall; the claim "unbounded policy floats never reach persist or spawn" needs both
    /// finiteness AND bounds to be true.
    pub max_start_delay_s: f64,
    pub max_heartbeat_s: f64,
    pub max_drain_timeout_s: f64,
    pub max_backoff_initial_s: f64,
    pub max_backoff_max_s: f64,
    pub max_max_log_bytes: u64,
}

impl Default for PolicyLimits {
    fn default() -> Self {
        PolicyLimits {
            min_heartbeat_s: 0.2,
            min_max_line_bytes: 64,
            min_drain_timeout_s: 0.0,
            min_backoff_factor: 1.0,
            max_max_line_bytes: 1 << 20,
            min_max_log_bytes: 1 << 20,
            max_start_delay_s: 3600.0,
            // round-2 W1: values 0<h<0.2 passed validation but the tick clamps to 0.2 while
            // gap comparisons use the raw h (lib.rs) -> sub-tick gap floods. Floor IS the clamp.
            max_heartbeat_s: 3600.0,
            max_drain_timeout_s: 3600.0,
            max_backoff_initial_s: 3600.0,
            max_backoff_max_s: 86400.0,
            max_max_log_bytes: 64 << 30,
        }
    }
}

/// Options for the live validate gate. `dry_run` renders the launch templates against
/// schema/desired WITHOUT resolving secrets; `check_process_env` additionally requires every
/// `{{ env.* }}` key to exist in this process — off by default (the spawner's environment may
/// legitimately differ from the validating one).
#[derive(Debug, Clone, Copy)]
pub struct ValidateOpts {
    pub dry_run: bool,
    pub check_process_env: bool,
}

impl Default for ValidateOpts {
    fn default() -> Self {
        ValidateOpts {
            dry_run: true,
            check_process_env: false,
        }
    }
}

fn is_finite(x: f64) -> bool {
    x.is_finite()
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

const SCHEMA_TYPES: [&str; 6] = ["int", "bool", "string", "float", "list", "enum"];

fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

#[derive(Debug, Clone)]
struct SchemaEntry {
    section: &'static str,
    name: String,
    ty: Option<String>,
    values: Option<Vec<Value>>,
    min: Option<f64>,
    max: Option<f64>,
    required: bool,
}

fn number_bound(v: Option<&Value>) -> Option<Result<f64, String>> {
    match v {
        None => None,
        Some(x) => Some(
            x.as_f64()
                .or_else(|| x.as_i64().map(|i| i as f64))
                .ok_or_else(|| format!("bound is not a number: {x}")),
        ),
    }
}

fn validate_schema(schema: &Value, reports: &mut Vec<ValidationReport>) -> Vec<SchemaEntry> {
    let Some(root) = schema.as_object() else {
        reports.push(ValidationReport::new(
            "schema",
            "schema.not_object",
            "schema must be a JSON object with args/env/request arrays",
        ));
        return Vec::new();
    };
    let mut entries = Vec::new();
    for section in ["args", "env", "request"] {
        let Some(sec_val) = root.get(section) else {
            continue;
        };
        let Some(arr) = sec_val.as_array() else {
            reports.push(ValidationReport::new(
                format!("schema.{section}"),
                "schema.section_not_array",
                format!("schema.{section} must be an array of entries"),
            ));
            continue;
        };
        for (idx, entry) in arr.iter().enumerate() {
            let base = format!("schema.{section}[{idx}]");
            let Some(obj) = entry.as_object() else {
                reports.push(ValidationReport::new(
                    base,
                    "schema.entry_not_object",
                    "schema entry must be an object",
                ));
                continue;
            };
            let name = match obj.get("name").and_then(|n| n.as_str()) {
                Some(n) if !n.trim().is_empty() => n.to_string(),
                Some(_) => {
                    reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].name"),
                        "schema.missing_name",
                        "schema entry name must be non-empty",
                    ));
                    String::new()
                }
                None => {
                    reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].name"),
                        "schema.missing_name",
                        "schema entry is missing name",
                    ));
                    String::new()
                }
            };

            let ty = match obj.get("type") {
                Some(t) => match t.as_str() {
                    Some(s) if SCHEMA_TYPES.contains(&s) => Some(s.to_string()),
                    Some(other) => {
                        reports.push(ValidationReport::new(
                            format!("schema.{section}[{idx}].type"),
                            "schema.invalid_type",
                            format!(
                                "schema type {other:?} is not one of {}",
                                SCHEMA_TYPES.join("|")
                            ),
                        ));
                        None
                    }
                    None => {
                        reports.push(ValidationReport::new(
                            format!("schema.{section}[{idx}].type"),
                            "schema.invalid_type",
                            "schema entry type must be a string",
                        ));
                        None
                    }
                },
                None => {
                    reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].type"),
                        "schema.missing_type",
                        "schema entry must declare a type",
                    ));
                    None
                }
            };

            let values = match obj.get("values") {
                Some(v) => match v.as_array() {
                    Some(arr) => Some(arr.clone()),
                    None => {
                        reports.push(ValidationReport::new(
                            format!("schema.{section}[{idx}].values"),
                            "schema.enum_values_not_array",
                            "schema enum values must be an array",
                        ));
                        None
                    }
                },
                None => None,
            };
            if ty.as_deref() == Some("enum") || obj.contains_key("values") {
                if values.as_ref().map_or(true, |v| v.is_empty()) {
                    reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].values"),
                        "schema.enum_values_empty",
                        "enum schema entry must declare a non-empty values list",
                    ));
                }
            }

            let min_res = number_bound(obj.get("min"));
            let max_res = number_bound(obj.get("max"));
            let mut min = None;
            let mut max = None;
            if let Some(r) = &min_res {
                match r {
                    Ok(n) => min = Some(*n),
                    Err(msg) => reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].min"),
                        "schema.invalid_bound",
                        msg.clone(),
                    )),
                }
            }
            if let Some(r) = &max_res {
                match r {
                    Ok(n) => max = Some(*n),
                    Err(msg) => reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].max"),
                        "schema.invalid_bound",
                        msg.clone(),
                    )),
                }
            }
            if let (Some(lo), Some(hi)) = (min, max) {
                if lo > hi {
                    reports.push(ValidationReport::new(
                        format!("schema.{section}[{idx}].min"),
                        "schema.min_gt_max",
                        format!("schema min {lo} exceeds max {hi}"),
                    ));
                }
            }

            // review W6: a schema `default` must satisfy its own type/min/max/enum — render
            // falls back to it unchecked, so an invalid default is a latent corrupt launch.
            if let Some(def) = obj.get("default") {
                let dpath = format!("schema.{section}[{idx}].default");
                if ty.is_none() {
                    reports.push(ValidationReport::new(
                        dpath,
                        "schema.default_invalid",
                        format!("default {def} declared but the entry has no valid type"),
                    ));
                } else if let Some(t) = ty.as_deref() {
                    let kind_ok = match t {
                        "int" => def.is_i64() || def.is_u64(),
                        "bool" => def.is_boolean(),
                        "float" => def.is_number(),
                        "string" => def.is_string(),
                        "list" => def.is_array(),
                        "enum" => values
                            .as_ref()
                            .map_or(false, |vals| vals.iter().any(|a| a == def)),
                        _ => false,
                    };
                    if !kind_ok {
                        reports.push(ValidationReport::new(
                            dpath,
                            "schema.default_invalid",
                            format!("default {def} violates type {t:?}"),
                        ));
                    } else if let Some(n) = def.as_f64() {
                        if min.map_or(false, |m| n < m) || max.map_or(false, |m| n > m) {
                            reports.push(ValidationReport::new(
                                dpath,
                                "schema.default_invalid",
                                format!("default {n} outside bounds {min:?}..{max:?}"),
                            ));
                        }
                    }
                }
            }

            entries.push(SchemaEntry {
                section,
                name,
                ty,
                values,
                min,
                max,
                required: obj.get("required").and_then(|r| r.as_bool()).unwrap_or(false),
            });
        }
    }
    entries
}

const ENVELOPE_KEYS: [&str; 14] = [
    "bridge",
    "definition",
    "model",
    "launch",
    "policy",
    "revision",
    "id",
    "host",
    "gpus",
    "notes",
    "capabilities",
    "schema",
    "expected_rendered",
    "extraction_spec",
];
const SECTION_KEYS: [&str; 5] = ["args", "env", "request", "config", "values"];

/// Reserved flat launch-view namespace (build_bundle's concrete cfg view when the definition
/// carries `[launch]` templates). Top-level instances of these keys are harness-injected, not
/// user-authored, so they MAY satisfy a required entry of the same name even though the
/// section-accurate rule otherwise forbids top-level satisfaction (review M4 exception).
const LAUNCH_VIEW_KEYS: [&str; 5] = ["exe", "cwd", "args", "env_file", "user"];

struct Candidate {
    section: Option<&'static str>,
    key: String,
    value: Value,
    path: String,
}

fn collect_candidates(desired: &serde_json::Map<String, Value>) -> Vec<Candidate> {
    let mut out = Vec::new();
    for section in ["args", "env", "request", "config", "values"] {
        if let Some(obj) = desired.get(section).and_then(|s| s.as_object()) {
            for (k, v) in obj {
                out.push(Candidate {
                    section: Some(section),
                    key: k.clone(),
                    value: v.clone(),
                    path: format!("desired.{section}.{k}"),
                });
            }
        }
    }
    for (k, v) in desired {
        if ENVELOPE_KEYS.contains(&k.as_str()) || SECTION_KEYS.contains(&k.as_str()) {
            continue;
        }
        out.push(Candidate {
            section: None,
            key: k.clone(),
            value: v.clone(),
            path: format!("desired.{k}"),
        });
    }
    out
}

fn find_entry<'a>(entries: &'a [SchemaEntry], cand: &Candidate) -> Option<&'a SchemaEntry> {
    if let Some(section) = cand.section {
        if section != "config" && section != "values" {
            return entries
                .iter()
                .find(|e| e.section == section && e.name == cand.key);
        }
    }
    entries.iter().find(|e| e.name == cand.key)
}

fn validate_desired_entry(
    entry: &SchemaEntry,
    v: &Value,
    path: &str,
    reports: &mut Vec<ValidationReport>,
) {
    match entry.ty.as_deref() {
        Some("int") => {
            if !(v.is_i64() || v.is_u64()) {
                reports.push(ValidationReport::new(
                    path,
                    "desired.type_mismatch",
                    format!("schema key {:?} expects int, got {}", entry.name, value_kind(v)),
                ));
            }
        }
        Some("bool") => {
            if !v.is_boolean() {
                reports.push(ValidationReport::new(
                    path,
                    "desired.type_mismatch",
                    format!("schema key {:?} expects bool, got {}", entry.name, value_kind(v)),
                ));
            }
        }
        Some("float") => {
            if !v.is_number() {
                reports.push(ValidationReport::new(
                    path,
                    "desired.type_mismatch",
                    format!("schema key {:?} expects float, got {}", entry.name, value_kind(v)),
                ));
            }
        }
        Some("string") => {
            if !v.is_string() {
                reports.push(ValidationReport::new(
                    path,
                    "desired.type_mismatch",
                    format!("schema key {:?} expects string, got {}", entry.name, value_kind(v)),
                ));
            }
        }
        Some("list") => {
            if !v.is_array() {
                reports.push(ValidationReport::new(
                    path,
                    "desired.type_mismatch",
                    format!("schema key {:?} expects list, got {}", entry.name, value_kind(v)),
                ));
            }
        }
        Some("enum") => {
            let ok = entry
                .values
                .as_ref()
                .map(|allowed| allowed.iter().any(|a| a == v))
                .unwrap_or(false);
            if !ok {
                reports.push(ValidationReport::new(
                    path,
                    "desired.enum_value",
                    format!(
                        "schema key {:?} enum value {v} is not in declared values {}",
                        entry.name,
                        entry
                            .values
                            .as_ref()
                            .map(|vals| format!("{vals:?}"))
                            .unwrap_or_else(|| "<absent>".to_string())
                    ),
                ));
            }
        }
        Some(_) | None => {}
    }

    if let Some(n) = v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)) {
        if let Some(min) = entry.min {
            if n < min {
                reports.push(ValidationReport::new(
                    path,
                    "desired.min_violation",
                    format!("schema key {:?}: value {n} below min {min}", entry.name),
                ));
            }
        }
        if let Some(max) = entry.max {
            if n > max {
                reports.push(ValidationReport::new(
                    path,
                    "desired.max_violation",
                    format!("schema key {:?}: value {n} above max {max}", entry.name),
                ));
            }
        }
    }
}

fn validate_desired(
    desired_value: &Value,
    entries: &[SchemaEntry],
    reports: &mut Vec<ValidationReport>,
) {
    // review M4: ONE canonical form — the JSON object build_bundle serializes. TOML-text
    // acceptance was a second, silently-different parsing path (values reached some checks but
    // never render), so it is gone.
    let desired: serde_json::Map<String, Value> = match desired_value {
        Value::Object(m) => m.clone(),
        other => {
            reports.push(ValidationReport::new(
                "desired",
                "desired.decode",
                format!(
                    "desired must be the JSON-object form from build_bundle, got {}",
                    value_kind(other)
                ),
            ));
            return;
        }
    };

    let candidates = collect_candidates(&desired);

    // desired keys ⊆ schema keys; the reserved flat launch-view namespace (build_bundle's
    // concrete cfg view when the definition has [launch] templates) is accepted with its
    // concrete types instead of an unknown_key report.
    const LAUNCH_VIEW: [(&str, &str); 5] = [
        ("exe", "string"),
        ("cwd", "string"),
        ("args", "list"),
        ("env_file", "string"),
        ("user", "string"),
    ];
    for cand in &candidates {
        if let Some(entry) = find_entry(entries, cand) {
            validate_desired_entry(entry, &cand.value, &cand.path, reports);
            continue;
        }
        if cand.section.is_none() {
            if let Some((_, want)) = LAUNCH_VIEW.iter().find(|(k, _)| *k == cand.key) {
                let ok = match *want {
                    "string" => cand.value.is_string(),
                    "list" => cand.value.is_array(),
                    _ => false,
                };
                if !ok {
                    reports.push(ValidationReport::new(
                        cand.path.clone(),
                        "desired.launch_view_type",
                        format!("reserved launch-view key {:?} must be {want}", cand.key),
                    ));
                }
                continue;
            }
        }
        reports.push(ValidationReport::new(
            cand.path.clone(),
            "desired.unknown_key",
            format!(
                "desired key {:?} is not declared by the definition schema (desired keys must be ⊆ schema keys)",
                cand.key
            ),
        ));
    }

    // required keys must be present in their OWN section (review M4: a top-level key never
    // satisfies a required args/env/request entry; config/values are the accepted flat views).
    for entry in entries {
        if !entry.required {
            continue;
        }
        let present = candidates.iter().any(|c| {
            c.key == entry.name
                && match c.section {
                    None => LAUNCH_VIEW_KEYS.contains(&entry.name.as_str()),
                    Some("config") | Some("values") => true,
                    Some(sec) => sec == entry.section,
                }
        });
        if !present {
            let path = match entry.section {
                "args" | "env" | "request" => format!("desired.{}.{}", entry.section, entry.name),
                _ => format!("desired.{}", entry.name),
            };
            reports.push(ValidationReport::new(
                path,
                "desired.missing_required",
                format!("required schema key {:?} is absent from desired", entry.name),
            ));
        }
    }
}

fn validate_templates(b: &Bundle, reports: &mut Vec<ValidationReport>) {
    // exe
    if b.launch.exe.trim().is_empty() {
        reports.push(ValidationReport::new(
            "exe",
            "launch.exe_empty",
            "launch exe template must be non-empty",
        ));
    }
    if let Err(e) = validate_template(&b.launch.exe, TemplateContext::LaunchText) {
        reports.push(ValidationReport::new("exe", e.code(), e.to_string()));
    }
    // args: path is args[i] so an illegal template in args[2] reports path args[2]
    for (i, arg) in b.launch.args.iter().enumerate() {
        if let Err(e) = validate_template(arg, TemplateContext::LaunchArg) {
            reports.push(ValidationReport::new(format!("args[{i}]"), e.code(), e.to_string()));
        }
    }
    if let Err(e) = validate_template(&b.launch.cwd, TemplateContext::LaunchText) {
        reports.push(ValidationReport::new("cwd", e.code(), e.to_string()));
    }
    if let Some(env_file) = &b.launch.env_file {
        if let Err(e) = validate_template(env_file, TemplateContext::LaunchText) {
            reports.push(ValidationReport::new("env_file", e.code(), e.to_string()));
        }
    }
    if let Some(user) = &b.launch.user {
        if let Err(e) = validate_template(user, TemplateContext::LaunchText) {
            reports.push(ValidationReport::new("user", e.code(), e.to_string()));
        }
    }
}

fn validate_policy(b: &Bundle, limits: PolicyLimits, reports: &mut Vec<ValidationReport>) {
    // review B2 + round-2 MAJOR-1: every policy float must be FINITE *and* WITHIN bounds —
    // NaN/inf panic Duration::from_secs_f64 (or serialize to a null-corrupt bundle), and a
    // finite 1e300 sleeps centuries or panics the Duration conversion after spawn. One report
    // per field (round-2 W1: non-finite values used to report twice).
    let p = &b.policy;
    fn check(
        reports: &mut Vec<ValidationReport>,
        path: &str,
        code: &str,
        x: f64,
        lo_ok: bool,
        lo_desc: &str,
        hi: f64,
    ) {
        if !x.is_finite() {
            reports.push(ValidationReport::new(
                path,
                code,
                format!("{path} must be finite and {lo_desc}, <= {hi} (got {x})"),
            ));
        } else if !lo_ok || x > hi {
            reports.push(ValidationReport::new(
                path,
                code,
                format!("{path} must be {lo_desc} and <= {hi} (got {x})"),
            ));
        }
    };
    check(
        reports,
        "policy.heartbeat_s",
        "policy.heartbeat_s",
        p.heartbeat_s,
        p.heartbeat_s > limits.min_heartbeat_s,
        &format!("> {}", limits.min_heartbeat_s),
        limits.max_heartbeat_s,
    );
    check(
        reports,
        "policy.start_delay_s",
        "policy.start_delay_s",
        p.start_delay_s,
        p.start_delay_s >= 0.0,
        ">= 0",
        limits.max_start_delay_s,
    );
    check(
        reports,
        "policy.drain_timeout_s",
        "policy.drain_timeout_s",
        p.drain_timeout_s,
        p.drain_timeout_s >= limits.min_drain_timeout_s,
        ">= 0",
        limits.max_drain_timeout_s,
    );
    if p.max_line_bytes < limits.min_max_line_bytes || p.max_line_bytes > limits.max_max_line_bytes {
        reports.push(ValidationReport::new(
            "policy.max_line_bytes",
            "policy.max_line_bytes",
            format!(
                "max_line_bytes must be in {}..={} (got {})",
                limits.min_max_line_bytes, limits.max_max_line_bytes, p.max_line_bytes
            ),
        ));
    }
    if p.max_log_bytes < limits.min_max_log_bytes || p.max_log_bytes > limits.max_max_log_bytes {
        reports.push(ValidationReport::new(
            "policy.max_log_bytes",
            "policy.max_log_bytes",
            format!(
                "max_log_bytes must be in {}..={} (got {})",
                limits.min_max_log_bytes, limits.max_max_log_bytes, p.max_log_bytes
            ),
        ));
    }
    let rb = &p.restart_backoff;
    check(
        reports,
        "policy.restart_backoff.initial_s",
        "policy.backoff",
        rb.initial_s,
        rb.initial_s > 0.0,
        "> 0",
        limits.max_backoff_initial_s,
    );
    check(
        reports,
        "policy.restart_backoff.max_s",
        "policy.backoff",
        rb.max_s,
        rb.max_s >= rb.initial_s,
        ">= initial_s",
        limits.max_backoff_max_s,
    );
    check(
        reports,
        "policy.restart_backoff.factor",
        "policy.backoff_factor",
        rb.factor,
        rb.factor >= limits.min_backoff_factor,
        ">= 1",
        f64::INFINITY,
    );
    if rb.crash_loop_limit < 1 {
        reports.push(ValidationReport::new(
            "policy.restart_backoff.crash_loop_limit",
            "policy.backoff",
            format!("crash_loop_limit must be >= 1 (got {})", rb.crash_loop_limit),
        ));
    }
}

/// Shape checks beyond schema/policy (review M4): formats that later phases JOIN on
/// (git-trailer revisions, artifact names) must be pinned at the door, and secret/env_file
/// references must be lexically contained BEFORE any resolution attempts (§4.4: containment
/// failures are validation errors, not runtime surprises).
fn validate_shapes(b: &Bundle, reports: &mut Vec<ValidationReport>) {
    if !is_hex(&b.model.sha256, 64) {
        reports.push(ValidationReport::new(
            "model.sha256",
            "shape.hex",
            format!("model.sha256 must be 64 hex chars (got {:?})", b.model.sha256),
        ));
    }
    for (path, v) in [
        ("definition_rev", &b.definition_rev),
        ("config_rev", &b.config_rev),
    ] {
        if !is_hex(v, 16) {
            reports.push(ValidationReport::new(
                path,
                "shape.hex",
                format!("{path} must be 16 hex chars (got {v:?})"),
            ));
        }
    }
    for (path, src) in [
        ("actions_toml", &b.actions_toml),
        ("probe_toml", &b.probe_toml),
    ] {
        if let Some(t) = src {
            if let Err(e) = t.parse::<toml::Value>() {
                reports.push(ValidationReport::new(
                    path,
                    "shape.toml_parse",
                    format!("{path} does not parse as TOML: {e}"),
                ));
            }
        }
    }
    for (i, (name, value)) in b.launch.ulimits.iter().enumerate() {
        let path = format!("launch.ulimits[{i}]");
        if name.trim().is_empty() {
            reports.push(ValidationReport::new(
                &path,
                "shape.ulimit_name",
                "ulimit name must be non-empty",
            ));
        }
        // value: "soft" or "soft:hard", both numeric or "unlimited"
        let parts: Vec<&str> = value.split(':').collect();
        let ok = |s: &str| s == "unlimited" || (s.parse::<u64>().is_ok() && !s.starts_with('-'));
        let well = match parts.len() {
            1 => ok(parts[0]),
            2 => ok(parts[0]) && ok(parts[1]),
            _ => false,
        };
        if !well {
            reports.push(ValidationReport::new(
                &path,
                "shape.ulimit_value",
                format!("ulimit {name:?} value must be \"soft[:hard]\" or \"unlimited\" (got {value:?})"),
            ));
        } else if parts.len() == 2 {
            if let (Ok(s), Ok(h)) = (parts[0].parse::<u64>(), parts[1].parse::<u64>()) {
                if s > h {
                    reports.push(ValidationReport::new(
                        &path,
                        "shape.ulimit_soft_gt_hard",
                        format!("ulimit {name:?} soft {s} exceeds hard {h}"),
                    ));
                }
            }
        }
    }
    if let Some(pm) = &b.launch.pid_match {
        if pm.trim().is_empty() {
            reports.push(ValidationReport::new(
                "launch.pid_match",
                "shape.pid_match_empty",
                "pid_match template must be non-blank when declared",
            ));
        }
    }
    // §4.4 lexical containment for secret:/env_file: refs in desired.env (+ launch.env_file)
    if let Some(env) = b.desired.get("env").and_then(|e| e.as_object()) {
        for (k, v) in env {
            let Some(s) = v.as_str() else { continue };
            for prefix in ["secret:", "env_file:"] {
                if let Some(rest) = s.strip_prefix(prefix) {
                    let path = format!("desired.env.{k}");
                    if rest.is_empty() {
                        // E7 pin: a bare prefix is never a valid reference — refused at
                        // validate time (the secrets layer refuses it defensively too).
                        reports.push(ValidationReport::new(
                            &path,
                            "desired.ref_empty",
                            format!(
                                "{prefix} reference has an empty name/path (§4.4 pin: a missing \
                                 secret is a refusal, never an empty string)"
                            ),
                        ));
                    } else if rest.contains('\0') {
                        reports.push(ValidationReport::new(
                            &path,
                            "desired.ref_invalid",
                            format!("{prefix} reference contains a NUL byte — refused at validation"),
                        ));
                    } else if rest.contains("..") || rest.starts_with('/') {
                        reports.push(ValidationReport::new(
                            &path,
                            "desired.ref_escape",
                            format!(
                                "{prefix} reference {rest:?} must be a contained relative name/path (§4.4); \"..\" and absolute paths are rejected at validation"
                            ),
                        ));
                    }
                }
            }
        }
    }
}

/// Dry-run render (review M4): render the launch templates against schema/desired WITHOUT
/// resolving secrets — catches missing cfg keys/defaults, `each` type errors and an empty
/// rendered exe at validate time instead of at 3 a.m. in the supervisor.
fn validate_dry_run(b: &Bundle, opts: ValidateOpts, reports: &mut Vec<ValidationReport>) {
    let rendered = if opts.check_process_env {
        crate::render::render_launch(b)
    } else {
        // env lookups succeed with a NON-EMPTY sentinel: an empty placeholder would render a
        // legal `exe = "{{ env.MY_BIN }}"` to "" and false-reject it as render.exe_empty_dryrun
        // (round-2 MAJOR-2). The sentinel only ever exists inside this dry-run.
        crate::render::render_launch_with_env(b, |_| Some("__lem_validate_sentinel__".to_string()))
    };
    match rendered {
        Ok(r) => {
            if r.exe.trim().is_empty() {
                reports.push(ValidationReport::new(
                    "exe",
                    "render.exe_empty_dryrun",
                    "rendered exe is empty",
                ));
            }
        }
        Err(e) => reports.push(ValidationReport::new("dry_run", e.code(), e.to_string())),
    }
}

/// Validate a bundle BEFORE anything is persisted or applied (§4.4).
/// Returns `Ok(())` or the full structured report list; `policy_limits` carries the policy floor
/// in force (`PolicyLimits::default()` is P2's floor).
pub fn validate_bundle(b: &Bundle, policy_limits: PolicyLimits) -> Result<(), Vec<ValidationReport>> {
    validate_bundle_opts(b, policy_limits, ValidateOpts::default())
}

/// Full gate with explicit options (see `ValidateOpts`).
pub fn validate_bundle_opts(
    b: &Bundle,
    policy_limits: PolicyLimits,
    opts: ValidateOpts,
) -> Result<(), Vec<ValidationReport>> {
    let mut reports: Vec<ValidationReport> = Vec::new();

    if let Err(reason) = validate_bridge_name(&b.bridge) {
        reports.push(ValidationReport::new(
            "bridge",
            "bridge.name",
            format!("invalid bridge name {:?}: {reason}", b.bridge),
        ));
    }

    let entries = validate_schema(&b.schema, &mut reports);
    validate_desired(&b.desired, &entries, &mut reports);
    validate_templates(b, &mut reports);

    if let Some(err_msg) = spec_check(&b.extraction_spec) {
        reports.push(ValidationReport::new(
            "extraction_spec",
            "extraction.parse",
            format!("extraction_spec does not parse: {err_msg}"),
        ));
    }

    validate_policy(b, policy_limits, &mut reports);
    validate_shapes(b, &mut reports);

    if opts.dry_run {
        validate_dry_run(b, opts, &mut reports);
    }

    if b.model.name.trim().is_empty() {
        reports.push(ValidationReport::new(
            "model.name",
            "model.name_empty",
            "model.name must be non-empty",
        ));
    }

    if reports.is_empty() {
        Ok(())
    } else {
        Err(reports)
    }
}
