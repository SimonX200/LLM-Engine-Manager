//! §7 declarative extraction spec (subset): the bridge-side caps, the rule grammar, and the
//! compiled-spec matcher (`CompiledSpec::ingest`) shared by the session machinery. Moved
//! verbatim out of the former `lib.rs` monolith (T4c move-only split) — behaviour unchanged;
//! `parse_spec`/`spec_check` stay crate-internal (the validation probe in `validate.rs` and the
//! prepare step in `session.rs` are their only callers).

use crate::R;
use lem_proto::TsSource;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::collections::HashMap;

// ---------------------------------------------------------------- extraction spec (§7 subset)

/// §7 bridge-side extraction caps (review G3): three concrete bounds make "pattern safety"
/// real instead of rhetorical (PLAN §7) — a compiled-size limit PER RULE, a rule-count cap per
/// spec, and a whole-spec string cap. Each violation names the offending rule/limit in the
/// error, so a refusal says WHAT broke, not just that something did.
///
/// P3-A2 note: the bridge keeps the full `regex` crate here on purpose — it is a finite-automata
/// engine (backtracking-free, §15), which is exactly what §7's safety argument requires; the
/// regex-lite split is gated by the P3 day-one spike (A2). The caps below bound the compiled
/// program either way.
pub const MAX_SPEC_BYTES: usize = 256 * 1024;
/// Max rules per spec — one rule = one table in any of the five sections (timestamp/level/
/// error/event/metric); patterns WITHIN an error rule are bounded by the per-rule size limit.
pub const MAX_RULES_PER_SPEC: usize = 64;
/// Compiled-size limit per rule (RegexBuilder::size_limit), bounding the `m` of §7's
/// pattern-size × line-length search bound.
pub const RULE_COMPILED_SIZE_LIMIT: usize = 128 * 1024;

/// Compile one rule pattern under the §7 per-rule compiled-size limit. The error names the
/// offending rule (and the limit when the compiled program is too big).
fn compile_rule(pattern: &str, rule: &str, what: &str) -> R<Regex> {
    RegexBuilder::new(pattern)
        .size_limit(RULE_COMPILED_SIZE_LIMIT)
        .build()
        .map_err(|e| match e {
            regex::Error::CompiledTooBig(_) => format!(
                "extraction rule {rule} ({what}) compiled program exceeds the §7 size limit \
                 {RULE_COMPILED_SIZE_LIMIT} bytes"
            )
            .into(),
            other => format!("extraction rule {rule} ({what}) does not compile: {other}").into(),
        })
}

#[derive(Debug, Default, Deserialize)]
pub struct ExtractSpec {
    #[serde(default)]
    timestamp: HashMap<String, TsRule>,
    #[serde(default)]
    level: HashMap<String, LevelRule>,
    #[serde(default)]
    error: HashMap<String, ErrRule>,
    #[serde(default)]
    event: HashMap<String, EventRule>,
    #[serde(default)]
    metric: HashMap<String, MetricRule>,
}

#[derive(Debug, Clone, Deserialize)]
struct TsRule {
    regex: String,
    #[serde(default = "at_start")]
    at: String,
    #[allow(dead_code)]
    format: Option<String>,
    date_from: Option<String>,
}
fn at_start() -> String {
    "start".into()
}
#[derive(Debug, Clone, Deserialize)]
struct LevelRule {
    regex: String,
    #[serde(default)]
    value_map: HashMap<String, String>,
    default_level: Option<String>,
}
#[derive(Debug, Deserialize)]
struct ErrRule {
    any_of: Vec<String>,
    #[serde(default)]
    unless: Vec<String>,
    event: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
struct EventRule {
    regex: String,
    #[serde(default)]
    fields: HashMap<String, String>,
}
#[derive(Debug, Clone, Deserialize)]
struct MetricRule {
    regex: String,
    name: String,
    #[allow(dead_code)]
    unit: Option<String>,
    #[serde(default = "cap_v")]
    capture: String,
}
fn cap_v() -> String {
    "v".into()
}

/// Rules compiled once at load, iterated in rule-name order (deterministic, §7).
pub struct CompiledSpec {
    ts: Vec<(String, Regex, TsRule)>,
    levels: Vec<(String, Regex, LevelRule)>,
    errors: Vec<(String, Vec<Regex>, Vec<Regex>, Option<String>)>,
    events: Vec<(String, Regex, EventRule)>,
    metrics: Vec<(String, Regex, MetricRule)>,
}

fn sorted<T>(m: &HashMap<String, T>) -> Vec<&String> {
    let mut k: Vec<_> = m.keys().collect();
    k.sort();
    k
}

impl CompiledSpec {
    pub fn compile(spec: &ExtractSpec) -> R<CompiledSpec> {
        Ok(CompiledSpec {
            ts: sorted(&spec.timestamp)
                .into_iter()
                .map(|n| {
                    Ok((
                        n.clone(),
                        compile_rule(&spec.timestamp[n].regex, &format!("timestamp.{n}"), "regex")?,
                        spec.timestamp[n].clone(),
                    ))
                })
                .collect::<R<Vec<_>>>()?,
            levels: sorted(&spec.level)
                .into_iter()
                .map(|n| {
                    Ok((
                        n.clone(),
                        compile_rule(&spec.level[n].regex, &format!("level.{n}"), "regex")?,
                        spec.level[n].clone(),
                    ))
                })
                .collect::<R<Vec<_>>>()?,
            errors: sorted(&spec.error)
                .into_iter()
                .map(|n| {
                    let r = &spec.error[n];
                    let any_of = r
                        .any_of
                        .iter()
                        .enumerate()
                        .map(|(i, p)| compile_rule(p, &format!("error.{n}"), &format!("any_of[{i}]")))
                        .collect::<R<Vec<_>>>()?;
                    let unless = r
                        .unless
                        .iter()
                        .enumerate()
                        .map(|(i, p)| compile_rule(p, &format!("error.{n}"), &format!("unless[{i}]")))
                        .collect::<R<Vec<_>>>()?;
                    Ok((n.clone(), any_of, unless, r.event.clone()))
                })
                .collect::<R<Vec<_>>>()?,
            events: sorted(&spec.event)
                .into_iter()
                .map(|n| {
                    Ok((
                        n.clone(),
                        compile_rule(&spec.event[n].regex, &format!("event.{n}"), "regex")?,
                        spec.event[n].clone(),
                    ))
                })
                .collect::<R<Vec<_>>>()?,
            metrics: sorted(&spec.metric)
                .into_iter()
                .map(|n| {
                    Ok((
                        n.clone(),
                        compile_rule(&spec.metric[n].regex, &format!("metric.{n}"), "regex")?,
                        spec.metric[n].clone(),
                    ))
                })
                .collect::<R<Vec<_>>>()?,
        })
    }

    /// §7 coverage floor: this can only enrich a record, never lose one — callers always keep `raw`.
    pub fn ingest(&self, raw: &str, run_date: &str) -> (Option<String>, TsSource, String, Option<String>, serde_json::Map<String, serde_json::Value>) {
        let mut ts_native = None;
        let mut ts_source = TsSource::Ingest;
        for (_, re, _rule) in &self.ts {
            if let Some(caps) = re.captures(raw) {
                let native = if let (Some(d), Some(t)) = (caps.name("date"), caps.name("time")) {
                    format!("{}T{}Z", d.as_str(), t.as_str())
                } else if let Some(s) = caps.name("stamp") {
                    // time-only engine (§6/§7 `date_from = "run_start"`)
                    format!("{run_date}T{}Z", s.as_str())
                } else {
                    continue;
                };
                ts_native = Some(native);
                ts_source = TsSource::Native;
                break;
            }
        }
        let mut level = "info".to_string();
        let mut default_level: Option<String> = None;
        for (_, re, rule) in &self.levels {
            if let Some(caps) = re.captures(raw) {
                if let Some(m) = caps.name("level") {
                    let raw_lv = m.as_str();
                    level = rule.value_map.get(raw_lv).cloned().unwrap_or_else(|| raw_lv.to_lowercase());
                    break;
                }
            }
            if rule.default_level.is_some() {
                default_level = rule.default_level.clone();
            }
        }
        if level == "info" {
            if let Some(d) = default_level {
                level = d;
            }
        }
        let mut event = None;
        let mut fields = serde_json::Map::new();
        for (name, pats, unless, ev) in &self.errors {
            let hit = pats.iter().any(|p| p.is_match(raw));
            let excused = unless.iter().any(|p| p.is_match(raw));
            if hit && !excused {
                level = "error".into();
                event = Some(ev.clone().unwrap_or_else(|| format!("error.{name}")));
                break;
            }
        }
        for (name, re, rule) in &self.events {
            if let Some(caps) = re.captures(raw) {
                event.get_or_insert_with(|| name.clone());
                for (f, ty) in &rule.fields {
                    if let Some(m) = caps.name(f) {
                        fields.insert(f.clone(), typed(m.as_str(), ty));
                    }
                }
            }
        }
        for (_, re, rule) in &self.metrics {
            if let Some(caps) = re.captures(raw) {
                if let Some(m) = caps.name(&rule.capture) {
                    fields.insert(rule.name.clone(), typed(m.as_str(), "float"));
                }
            }
        }
        (ts_native, ts_source, level, event, fields)
    }
}

fn typed(s: &str, ty: &str) -> serde_json::Value {
    match ty {
        "float" => s.parse::<f64>().map(|v| serde_json::json!(v)).unwrap_or_else(|_| serde_json::json!(s)),
        "int" => s.parse::<i64>().map(|v| serde_json::json!(v)).unwrap_or_else(|_| serde_json::json!(s)),
        _ => serde_json::json!(s),
    }
}

pub(crate) fn parse_spec(toml_text: &str) -> R<CompiledSpec> {
    // §7 whole-spec string cap (review G3): bounded BEFORE parse, so an absurd spec is refused
    // with the number that broke it.
    if toml_text.len() > MAX_SPEC_BYTES {
        return Err(format!(
            "extraction_spec is {} bytes, cap is {MAX_SPEC_BYTES} bytes (§7 spec-string bound)",
            toml_text.len()
        )
        .into());
    }
    let spec: ExtractSpec = toml::from_str(toml_text)?;
    // §7 rule-count cap (review G3): one rule = one table in any of the five sections.
    let rules = spec.timestamp.len()
        + spec.level.len()
        + spec.error.len()
        + spec.event.len()
        + spec.metric.len();
    if rules > MAX_RULES_PER_SPEC {
        return Err(format!(
            "extraction_spec declares {rules} rules, cap is {MAX_RULES_PER_SPEC} per spec \
             (§7 rule-count bound)"
        )
        .into());
    }
    CompiledSpec::compile(&spec)
}

/// Validation-only probe used by `validate.rs`: does extraction_spec parse & compile WITHIN the
/// §7 bridge-side caps (spec-string ≤ 256 KiB, ≤ 64 rules, per-rule compiled size ≤ 128 KiB)?
/// `None` = ok; `Some(message)` names the offending rule/limit on violation.
pub(crate) fn spec_check(toml_text: &str) -> Option<String> {
    match parse_spec(toml_text) {
        Ok(_) => None,
        Err(e) => Some(e.to_string()),
    }
}

#[cfg(test)]
#[path = "internal_tests/spec.rs"]
mod internal_tests;
