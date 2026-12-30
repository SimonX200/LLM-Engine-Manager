//! lem-bridge — bundle persistence (§4.4: `bundle_store.rs`, atomic write + fsync + prev
//! rotation + degraded boot load), §4.4 secrets (`secrets.rs`: contained `secret:`/`env_file:`
//! resolution, mode gate, conservative scrub set, `waiting_for_secret` refs), validate-before-
//! apply (§4.4: `validate.rs`), §11 template render (`render.rs`), line reader with ingest
//! ordering (§6), declarative extraction (§7 subset), spawn (§4.2), supervised lifecycle
//! (`supervisor.rs`: single-instance lock, boot gate, waiting_for_secret retry, backoff /
//! crash-loop, drain, pid adoption). Depends on NO server crate — only lem-proto (§4.6/§19).
//! All engine behaviour comes from the bundle; there is no engine knowledge here (§10/§11):
//! grep this file for engine names and find none.
pub mod bundle_store;
pub mod render;
pub mod secrets;
#[cfg(test)]
pub mod test_fixtures;
pub mod supervisor;
pub mod validate;

use crate::secrets::{scrub_json_text, scrub_secrets};
use lem_proto::{now_utc, sha256_hex, BridgeState, Bundle, LogRecord, RecordKind, TsSource};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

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

fn parse_spec(toml_text: &str) -> R<CompiledSpec> {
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

/// §6 line cap: BYTE-based and UTF-8-safe. A line longer than `max_line_bytes` is cut at the
/// largest char boundary ≤ the cap (never mid-character), and the marker reports the number of
/// bytes removed. Returns `(truncated, raw)`.
fn cap_line(raw_full: &str, max_line_bytes: usize) -> (bool, String) {
    if raw_full.len() <= max_line_bytes {
        return (false, raw_full.to_string());
    }
    let mut cut_at = max_line_bytes;
    while !raw_full.is_char_boundary(cut_at) {
        cut_at -= 1;
    }
    let cut = &raw_full[..cut_at];
    let n = raw_full.len() - cut_at;
    (true, format!("{cut} [truncated {n} bytes]"))
}

// ---------------------------------------------------------------- bundle persistence (§4.4)

/// Path view of a bridge's runtime state. The persistence/load logic lives in `bundle_store`
/// (single source: atomic tmp + fsync + dir-fsync + rotation + degraded prev fallback);
/// `persist_bundle`/`load_bundle` here are thin delegations kept for callers (CLI push, boot
/// path) and the existing unit surface.
///
/// Transitional asymmetry (T3): the CLI's `bridge push` plays the server and calls
/// `persist_bundle` here directly; the authoritative reader is `load_bundle` in `bundle_store`.
/// T8's push-over-transport delivers bundles to the bridge process itself, retiring the CLI's
/// direct write.
pub struct BridgePaths {
    pub state_root: PathBuf,
}
impl BridgePaths {
    pub fn dir(&self, name: &str) -> PathBuf {
        self.state_root.join("bridges").join(name)
    }
    pub fn bundle(&self, name: &str) -> PathBuf {
        self.dir(name).join(bundle_store::BUNDLE_FILE)
    }
    pub fn bundle_prev(&self, name: &str) -> PathBuf {
        self.dir(name).join(bundle_store::BUNDLE_PREV_FILE)
    }
    pub fn rendered(&self, name: &str) -> PathBuf {
        self.dir(name).join("rendered.argv.json")
    }
    pub fn wal(&self, name: &str) -> PathBuf {
        self.dir(name).join("wal")
    }

    /// boot-policy load (§4.4) through the single authoritative loader in `bundle_store`:
    /// reads `bundle.json` only; corrupt current falls back to `bundle.prev.json` with the
    /// `degraded` marker; both corrupt ⇒ Err; missing ⇒ None.
    pub fn load_bundle(&self, name: &str) -> R<Option<bundle_store::PersistedBundle>> {
        bundle_store::load_bundle(&self.state_root, name)
    }

    /// atomic write + fsync + dir-fsync + single-level prev rotation (§4.4), delegated to
    /// `bundle_store::persist_bundle` (same writer the CLI push uses today — transitional,
    /// retired by T8 transport push).
    pub fn persist_bundle(&self, b: &Bundle) -> R<()> {
        bundle_store::persist_bundle(&self.state_root, b)
    }

    /// §4.4 validate-before-apply gate + atomic persist in one call
    /// (`bundle_store::apply_bundle`). Every bundle writer must use THIS, not `persist_bundle`.
    pub fn apply_bundle(&self, b: &Bundle) -> R<()> {
        bundle_store::apply_bundle(&self.state_root, b, crate::validate::PolicyLimits::default())
    }
}

// ---------------------------------------------------------------- spawn + ingest (§4.2, §6)

#[derive(Debug)]
pub struct RunOutcome {
    pub run_id: String,
    pub records: u64,
    pub exit_code: Option<i32>,
    pub crash_class: String,
    pub artifact_bytes: Vec<u8>,
}

/// Everything a session needs BEFORE the engine is spawned: the parsed extraction spec, the
/// rendered launch view, the resolved env + conservative scrub set, and the per-run identity.
/// Built by `prepare_session` — the single prepare step shared by the one-shot `run_bridge`
/// path and the §4.2 supervisor's per-session loop (T4b: one implementation, no forks).
pub(crate) struct PreparedSession {
    pub spec: CompiledSpec,
    pub rendered: render::Rendered,
    pub env: BTreeMap<String, String>,
    pub secret_values: Vec<String>,
    pub run_id: String,
    pub run_start: Instant,
    pub run_date: String,
}

/// Why a session could not be prepared. `MissingSecrets` is the §4.4 WAIT state (the unified
/// `missing` list, review E5 shape); `Failed` is any other render/resolve refusal (mode gate,
/// containment escape, IO…) — fatal for the caller, never a wait.
pub(crate) enum PrepareError {
    MissingSecrets { missing: Vec<String> },
    Failed(String),
}

/// Render + resolve for ONE session attempt: parse the extraction spec, generate the run id,
/// render the launch templates (§11), persist `rendered.argv.json` (references only, §4.4 —
/// written BEFORE secret resolution so a missing secret still leaves the launch view on
/// disk), and resolve the `secret:`/`env_file:` refs (`secrets.rs` single source).
///
/// Validation is NOT part of this step: the §4.4 validate-before-apply boot gate lives with
/// each caller (`run_bridge` and the supervisor each run `validate_bundle` once at boot).
pub(crate) fn prepare_session(
    b: &Bundle,
    paths: &BridgePaths,
    secrets_dir: Option<&Path>,
) -> Result<PreparedSession, PrepareError> {
    let spec = parse_spec(&b.extraction_spec).map_err(|e| PrepareError::Failed(e.to_string()))?;
    let run_start = Instant::now();
    let run_date = now_utc()[..10].to_string();
    let run_id = format!(
        "{}-{}",
        b.bridge,
        &sha256_hex(format!("{:?}", std::time::SystemTime::now()).as_bytes())[..10]
    );

    // T2: bridge-side rendering of the raw launch templates (§11 one grammar). The Rendered
    // struct supplies exe/args/cwd/env_file + env_refs AS WRITTEN (secret:/env_file: references,
    // never resolved values — resolution stays T3/§4.4). rendered.argv.json keeps the reference
    // values and the bundle content hash.
    let rendered =
        render::render_launch(b).map_err(|e| PrepareError::Failed(e.to_string()))?;
    let rendered_path = paths.rendered(&b.bridge);
    std::fs::create_dir_all(rendered_path.parent().unwrap())
        .map_err(|e| PrepareError::Failed(format!("create rendered-argv dir: {e}")))?;
    std::fs::write(
        &rendered_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "run_id": run_id, "exe": rendered.exe, "args": rendered.args, "cwd": rendered.cwd,
            "env": rendered.env_refs, "bundle_sha256": b.content_sha256(),
        }))
        .map_err(|e| PrepareError::Failed(format!("serialize rendered.argv.json: {e}")))?,
    )
    .map_err(|e| PrepareError::Failed(format!("write rendered.argv.json: {e}")))?;

    // §4.4 secrets single source (`secrets.rs`): resolve `secret:<name>` and `env_file:<path>`
    // as written, enforce containment/mode/size gates, and collect the conservative scrub set
    // (every resolved secret/env_file value; plain literals never).
    let (env, secret_values) = match secrets::resolve_env(&rendered.env_refs, secrets_dir) {
        Ok(pair) => pair,
        Err(e) if e.code == "missing_secret" => {
            // `e.missing` carries the UNIFIED prefixed shape (review E5): every entry is
            // `secret:<name>` or `env_file:<path>`, sorted and deduped.
            return Err(PrepareError::MissingSecrets { missing: e.missing });
        }
        Err(e) => return Err(PrepareError::Failed(e.to_string())),
    };
    // §4.4: resolved secret VALUES (secret: contents + EVERY env_file resolved value) are
    // scrubbed from every log record by the bridge itself, independent of [redact.*] rules;
    // plain literal env values never enter the set.
    Ok(PreparedSession {
        spec,
        rendered,
        env,
        secret_values,
        run_id,
        run_start,
        run_date,
    })
}

/// One lifecycle event out of `run_session` (T4b): the supervisor maps these to status.json
/// transitions + `engine.pid` bookkeeping without owning any of the ingest machinery.
pub(crate) enum SessionEvent {
    /// The engine child was spawned — the pid is handed over immediately.
    Spawned(u32),
    /// The drain began: SIGTERM was forwarded to the engine (§4.2 graceful drain).
    Draining,
}

pub(crate) struct SessionRequest<'a> {
    pub bundle: &'a Bundle,
    pub paths: &'a BridgePaths,
    pub prepared: &'a PreparedSession,
    /// Supervisor drain watch (§4.2): when this flag flips true, the ingest loop forwards
    /// SIGTERM to the engine, waits `drain_timeout`, then SIGKILLs if it is still alive.
    /// `None` = one-shot (`run_bridge`): no drain, original heartbeat polling cadence.
    pub stop: Option<&'a AtomicBool>,
    pub drain_timeout: Duration,
    /// Lifecycle events (spawn pid / drain start). ONE event closure — the supervisor's
    /// status writer stays under a single mutable borrow.
    pub on_event: Option<&'a mut dyn FnMut(SessionEvent)>,
    /// Keep the in-memory artifact copy (the CLI one-shot publishes it). The supervisor
    /// passes false: the WAL file is its durable record and a long session must not buffer
    /// the whole log in RAM.
    pub collect_artifact: bool,
}

#[derive(Debug)]
pub(crate) struct SessionOutcome {
    pub run_id: String,
    pub records: u64,
    pub exit_code: Option<i32>,
    pub crash_class: String,
    pub artifact_bytes: Vec<u8>,
    /// Engine pid — 0 when the session was aborted before spawn (stop flag observed during
    /// `start_delay_s`).
    pub pid: u32,
    /// Wall time from spawn to engine reap — the supervisor's crash-classification input
    /// (quick-crash threshold: `supervisor::CRASH_QUICK_S`). Zero when aborted.
    pub survived: Duration,
    /// True when the stop flag was observed during the session (drain ran, or the session
    /// was aborted before spawn).
    pub stop_observed: bool,
    /// True when SIGKILL was needed after the drain timeout expired.
    pub killed: bool,
}

/// Spawn + ingest ONE engine session: start_delay → spawn → reader threads → §6 ordering +
/// §4.4 scrub → per-run WAL → (§4.2 drain watch) → reap. The shared core under the one-shot
/// `run_bridge` path AND the supervisor's session loop (T4b: no copy-paste forks).
pub(crate) fn run_session(req: SessionRequest<'_>) -> R<SessionOutcome> {
    let SessionRequest {
        bundle: b,
        paths,
        prepared,
        stop,
        drain_timeout,
        mut on_event,
        collect_artifact,
    } = req;
    let spec = &prepared.spec;
    let rendered = &prepared.rendered;
    let env = &prepared.env;
    let secret_values = &prepared.secret_values;
    let run_id = prepared.run_id.as_str();
    let run_start = &prepared.run_start;
    let run_date = prepared.run_date.as_str();
    let aborted = |stop_observed: bool| SessionOutcome {
        run_id: run_id.to_string(),
        records: 0,
        exit_code: None,
        crash_class: "aborted".to_string(),
        artifact_bytes: Vec::new(),
        pid: 0,
        survived: Duration::ZERO,
        stop_observed,
        killed: false,
    };

    // §4.4 boot policy: start_delay_s before the engine comes up — stop-aware (sliced sleep)
    // when the supervisor watches, plain sleep on the one-shot path (identical to before).
    if b.policy.start_delay_s > 0.0 {
        let d = Duration::from_secs_f64(b.policy.start_delay_s);
        match stop {
            None => std::thread::sleep(d),
            Some(flag) => {
                let deadline = Instant::now() + d;
                while Instant::now() < deadline {
                    if flag.load(Ordering::SeqCst) {
                        return Ok(aborted(true));
                    }
                    std::thread::sleep((deadline - Instant::now()).min(Duration::from_millis(50)));
                }
            }
        }
    }
    if let Some(flag) = stop {
        if flag.load(Ordering::SeqCst) {
            return Ok(aborted(true));
        }
    }
    let spawn_instant = Instant::now();
    let mut child: Child = Command::new(&rendered.exe)
        .args(&rendered.args)
        .current_dir(&rendered.cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {} failed: {e}", rendered.exe))?;
    let engine_pid = child.id();
    if let Some(h) = on_event.as_mut() {
        (*h)(SessionEvent::Spawned(engine_pid));
    }

    // reader thread: physical lines (bytes, lossy) to the main loop (§6.1)
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let out = child.stdout.take().expect("stdout piped");
    let err = child.stderr.take().expect("stderr piped");
    std::thread::spawn(move || {
        let tx_err = tx.clone();
        let _err_task = std::thread::spawn(move || {
            let mut r = BufReader::new(err);
            let mut buf = Vec::new();
            while let Ok(n) = r.read_until(b'\n', &mut buf) {
                if n == 0 {
                    break;
                }
                if tx_err.send(std::mem::take(&mut buf)).is_err() {
                    break;
                }
            }
        });
        let mut r = BufReader::new(out);
        let mut buf = Vec::new();
        while let Ok(n) = r.read_until(b'\n', &mut buf) {
            if n == 0 {
                break;
            }
            if tx.send(std::mem::take(&mut buf)).is_err() {
                break;
            }
        }
    });

    let wal_dir = paths.wal(&b.bridge);
    // The WAL is this session's durable record (§4.2): no WAL, no session. If the WAL cannot
    // be opened AFTER the engine is up, the error path must not leak the child — kill + reap
    // it, then fail (T4b repair: the spliced `?` here orphaned the engine on IO failure).
    let mut wal = match std::fs::create_dir_all(&wal_dir).and_then(|()| {
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(wal_dir.join(format!("{run_id}.jsonl")))
    }) {
        Ok(w) => w,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("open WAL for {run_id}: {e}").into());
        }
    };
    let mut artifact: Vec<u8> = Vec::new();
    let mut seq: u64 = 0;
    let mut records: u64 = 0;
    let mut last_emit = Instant::now();
    let hb = Duration::from_secs_f64(b.policy.heartbeat_s.max(0.2));

    let mut emit = |bytes: &[u8], kind: RecordKind, seq_v: u64, update_idx: u32, idle_s: Option<f64>| {
        let (raw, ts_native, ts_source, level, event, fields): (
            String,
            Option<String>,
            TsSource,
            String,
            Option<String>,
            serde_json::Map<String, serde_json::Value>,
        ) = if kind == RecordKind::Gap {
            // §6: a gap marker is `{"level":"gap","idle_s":N}` — never a log level, and
            // extraction does not run on it: raw is empty by construction yet skipping the spec
            // keeps even a rule matching "" from attaching ts/event/fields to the marker.
            (
                String::new(),
                None,
                TsSource::Ingest,
                "gap".to_string(),
                None,
                serde_json::Map::new(),
            )
        } else {
            // §4.4: scrub resolved secret values BEFORE the line becomes a record — the single
            // point covering WAL, artifact and any future forwarding. Scrubbing before cap_line
            // also prevents a hidden secret from leaking as a truncated prefix.
            let raw_full = scrub_secrets(&String::from_utf8_lossy(bytes), secret_values);
            let (truncated, capped) = cap_line(&raw_full, b.policy.max_line_bytes);
            let raw = capped.strip_suffix('\n').unwrap_or(&capped).to_string();
            let (ts_native, ts_source, level, event, mut fields) = spec.ingest(&raw, run_date);
            let ts_native = ts_native.map(|s| scrub_secrets(&s, secret_values));
            let event = event.map(|s| scrub_secrets(&s, secret_values));
            for v in fields.values_mut() {
                scrub_json_text(v, secret_values);
            }
            if truncated {
                fields.insert("truncated".into(), serde_json::json!(true));
            }
            (raw, ts_native, ts_source, level, event, fields)
        };
        let rec = LogRecord {
            run_id: run_id.to_string(),
            engine_id: b.bridge.clone(),
            config_rev: b.config_rev.clone(),
            definition_rev: b.definition_rev.clone(),
            seq: seq_v,
            update_idx,
            ingest_ts: now_utc(),
            mono_ns: run_start.elapsed().as_nanos() as u64,
            kind,
            ts_native,
            ts_source,
            level,
            raw,
            event,
            fields,
            idle_s,
        };
        let line = serde_json::to_string(&rec).expect("record serializes");
        let _ = writeln!(wal, "{line}"); // WAL: own persistence (§4.2)
        if collect_artifact {
            let _ = writeln!(artifact, "{line}"); // what the harness will publish as artifact
        }
        records += 1;
    };

    // one physical line = one seq; `\r` rewrites are update events on that seq (§6.1).
    // macro, not closure, to keep the borrow checker out of the hot loop's way.
    macro_rules! handle_physical {
        ($buf:expr) => {{
            let mut s = &$buf[..];
            while s.last() == Some(&b'\n') || s.last() == Some(&b'\r') {
                s = &s[..s.len() - 1];
            }
            seq += 1;
            let seq_now = seq;
            if s.contains(&b'\r') {
                // update_idx 0 for the first record of the physical line; n for its n-th \r
                // update sharing the seq (§6.1) — dedup key (run_id, seq, update_idx) (§4.4).
                let mut idx: u32 = 0;
                for p in s.split(|x| *x == b'\r') {
                    if p.is_empty() {
                        continue; // trailing \r or "a\r\n" — no empty record (§6.1)
                    }
                    emit(
                        p,
                        if idx == 0 { RecordKind::Line } else { RecordKind::Update },
                        seq_now,
                        idx,
                        None,
                    );
                    idx += 1;
                }
            } else {
                emit(s, RecordKind::Line, seq_now, 0, None);
            }
            last_emit = Instant::now();
        }};
    }

    // §4.2 drain watch + ingest loop. Polling cadence: the one-shot keeps the heartbeat
    // cadence exactly; a supervised session polls at ≤100 ms so a stop request is answered
    // promptly and the drain deadline is respected even with a long production heartbeat.
    let mut reaped: Option<ExitStatus> = None;
    let mut term_sent = false;
    let mut kill_sent = false;
    let mut drain_deadline: Option<Instant> = None;
    let tick = match stop {
        Some(_) => hb.min(Duration::from_millis(100)),
        None => hb,
    };
    loop {
        if let Some(flag) = stop {
            if flag.load(Ordering::SeqCst) {
                if !term_sent {
                    term_sent = true;
                    drain_deadline = Some(Instant::now() + drain_timeout);
                    if let Some(p) = rustix::process::Pid::from_raw(engine_pid as i32) {
                        let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
                    }
                    if let Some(h) = on_event.as_mut() {
                        (*h)(SessionEvent::Draining);
                    }
                } else if let Some(dl) = drain_deadline {
                    if !kill_sent && Instant::now() >= dl {
                        kill_sent = true;
                        if let Some(p) = rustix::process::Pid::from_raw(engine_pid as i32) {
                            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                        }
                    }
                }
            }
        }
        match rx.recv_timeout(tick) {
            Ok(buf) => handle_physical!(buf),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let idle = last_emit.elapsed().as_secs_f64();
                if idle >= b.policy.heartbeat_s {
                    seq += 1;
                    emit(b"", RecordKind::Gap, seq, 0, Some((idle * 10.0).round() / 10.0));
                    last_emit = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(buf) = rx.try_recv() {
            handle_physical!(buf);
        }
        if reaped.is_none() {
            if let Some(st) = child.try_wait().ok().flatten() {
                reaped = Some(st);
                // Child gone: drain EVERYTHING the reader threads still hold, then stop.
                // T4b repair — the spliced `rx.recv().is_err()` probe CONSUMED (and dropped)
                // one final line when it raced the readers: a log line may never be lost at
                // session end. The readers disconnect once the child's pipe write-ends close
                // (guaranteed post-exit), so Disconnected always terminates this drain.
                loop {
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(buf) => handle_physical!(buf),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    }
                }
                // The drain loop's final `last_emit` update is intentionally never read: the
                // child is gone and the session ends here (no further gap checks).
                let _ = last_emit;
                break;
            }
        }
        while let Ok(buf) = rx.try_recv() {
            handle_physical!(buf);
        }
    }
    let status = match reaped {
        Some(s) => s,
        None => child.wait()?,
    };
    let survived = spawn_instant.elapsed();
    let exit_code = status.code();
    let crash_class = if status.success() {
        "ok"
    } else if status.signal().is_some() {
        "signal"
    } else {
        "error_exit"
    };
    wal.flush()?;
    Ok(SessionOutcome {
        run_id: run_id.to_string(),
        records,
        exit_code,
        crash_class: crash_class.to_string(),
        artifact_bytes: artifact,
        pid: engine_pid,
        survived,
        stop_observed: term_sent,
        killed: kill_sent,
    })
}

pub fn run_bridge(
    b: &Bundle,
    paths: &BridgePaths,
    secrets_dir: Option<&Path>,
) -> R<RunOutcome> {
    // §4.4 boot gate (review B1): a persisted bundle is validated BEFORE any spawn or state
    // write — a hand-edited or corrupt-but-parseable cache is refused, never executed.
    if let Err(reports) = crate::validate::validate_bundle(
        b,
        crate::validate::PolicyLimits::default(),
    ) {
        return Err(format!(
            "bundle failed validation at boot (§4.4 validate-before-apply): {}",
            crate::validate::join_reports(&reports)
        )
        .into());
    }
    let prepared = match prepare_session(b, paths, secrets_dir) {
        Ok(p) => p,
        Err(PrepareError::MissingSecrets { missing }) => {
            // waiting_for_secret, not a crash loop (§4.4); wire string from BridgeState.
            let status = paths.dir(&b.bridge).join("status.json");
            std::fs::write(
                &status,
                serde_json::to_vec_pretty(&serde_json::json!({
                    "state": serde_json::to_value(BridgeState::WaitingForSecret)?,
                    "missing": missing,
                    "at": now_utc()
                }))?,
            )?;
            return Err(format!("missing_secret: {}", missing.join(",")).into());
        }
        Err(PrepareError::Failed(e)) => return Err(e.into()),
    };
    let outcome = run_session(SessionRequest {
        bundle: b,
        paths,
        prepared: &prepared,
        stop: None,
        drain_timeout: Duration::ZERO,
        on_event: None,
        collect_artifact: true,
    })?;
    Ok(RunOutcome {
        run_id: outcome.run_id,
        records: outcome.records,
        exit_code: outcome.exit_code,
        crash_class: outcome.crash_class,
        artifact_bytes: outcome.artifact_bytes,
    })
}

// ---------------------------------------------------------------- tests (fixture-driven, §17.6)

#[cfg(test)]
mod tests {
    use super::*;
    use lem_proto::{ApplyPolicy, LaunchTemplate, ModelRef, Policy, RestartBackoff};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

    /// RAII temp-dir guard: `/tmp/lem-br-*` is removed even when a test panics mid-way.
    struct TempDir {
        path: PathBuf,
    }
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "lem-br-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// T3 mode gate (§4.4): secrets-dir entries must be owner-readable with group/other bits
    /// clear (0400/0600 ok) or resolution fails closed `secret_mode`.
    fn write_secret_file(path: &Path, content: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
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

    fn spec() -> CompiledSpec {
        parse_spec(&spec_toml()).unwrap()
    }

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

    /// Bundle v2 fixture for bridge unit tests: raw launch templates are LITERAL templates
    /// (no expressions) rendered bridge-side by `render::render_launch`; env references live in
    /// `desired.env` and are preserved as written in `Rendered.env_refs`.
    fn test_bundle(exe: &str, args: Vec<String>, tag: &str) -> (Bundle, BridgePaths, TempDir) {
        let tmp = TempDir::new(tag);
        let state_root = tmp.path().join("state");
        let env_refs: BTreeMap<String, String> = BTreeMap::new();
        let expected_rendered = serde_json::json!({
            "exe": exe,
            "args": args.clone(),
            "cwd": "/",
            "env": env_refs.clone(),
        });
        let b = Bundle {
            bridge: "unit-test".into(),
            definition: "unit-def".into(),
            definition_rev: "0123456789abcdef".into(),
            config_rev: "deadbeefdeadbeef".into(),
            launch: LaunchTemplate {
                exe: exe.into(),
                args,
                cwd: "/".into(),
                env_file: None,
                user: None,
                ulimits: vec![],
                pid_match: None,
            },
            schema: serde_json::json!({"args": [], "env": [], "request": []}),
            desired: serde_json::json!({"bridge": "unit-test", "env": {}}),
            extraction_spec: spec_toml(),
            model: ModelRef {
                name: "test".into(),
                sha256: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
                path: None,
            },
            policy: Policy {
                start_delay_s: 0.0,
                heartbeat_s: 0.3,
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
            },
            capabilities: serde_json::json!({}),
            actions_toml: None,
            probe_toml: None,
            expected_rendered,
            grant: None,
        };
        (b, BridgePaths { state_root }, tmp)
    }

    /// Set one env reference in the desired config (rendered into `Rendered.env_refs` as
    /// written) AND declare it in the schema — §4.4 wants desired.env ⊆ schema.env, and the
    /// now-live boot gate enforces exactly that.
    fn set_env_ref(b: &mut Bundle, key: &str, value: &str) {
        b.schema["env"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": key, "type": "string"}));
        b.desired["env"]
            .as_object_mut()
            .expect("desired.env object")
            .insert(key.into(), serde_json::json!(value));
    }

    #[test]
    fn cr_rewrites_share_one_seq_as_updates() {
        let (mut b, paths, _tmp) = test_bundle(
            "/bin/sh",
            vec![
                "-c".into(),
                "printf 'load: 1%%\\rload: 2%%\\rload: 3%%\\nnext line\\n'".into(),
            ],
            "cr",
        );
        b.bridge = "cr-test".into();
        let o = run_bridge(&b, &paths, None).unwrap();
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let lines: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 4, "3 CR updates on physical line 1 + next physical line");
        // §6.1: all three records of one physical line share seq 1; the next physical line gets
        // seq 2 and its first record must reset update_idx to 0 (omitted on the wire).
        assert_eq!(lines.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 1, 1, 2]);
        assert_eq!(
            lines.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(),
            vec!["load: 1%", "load: 2%", "load: 3%", "next line"]
        );
        assert_eq!(
            lines.iter().map(|r| r.kind).collect::<Vec<_>>(),
            vec![RecordKind::Line, RecordKind::Update, RecordKind::Update, RecordKind::Line]
        );
        // §4.4/§6.1 dedup key (run_id, seq, update_idx): 0 for the physical line's first
        // record, n for its n-th `\r` update sharing the same seq; resets per line.
        assert_eq!(
            lines.iter().map(|r| r.update_idx).collect::<Vec<_>>(),
            vec![0, 1, 2, 0]
        );
        assert_eq!(
            lines.iter().map(|r| r.definition_rev.as_str()).collect::<Vec<_>>(),
            vec!["0123456789abcdef"; 4]
        );
        // Wire pins: update_idx 0 is OMITTED; updates carry exact increasing `"update_idx":n`.
        let vals: Vec<serde_json::Value> = txt
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            !vals[0].as_object().unwrap().contains_key("update_idx"),
            "first record of physical line 1 must omit update_idx 0: {}",
            vals[0]
        );
        assert_eq!(vals[1]["update_idx"], serde_json::json!(1), "{}", vals[1]);
        assert_eq!(vals[2]["update_idx"], serde_json::json!(2), "{}", vals[2]);
        assert!(
            !vals[3].as_object().unwrap().contains_key("update_idx"),
            "first record of physical line 2 must omit update_idx 0: {}",
            vals[3]
        );
        assert!(vals[1].to_string().contains("\"update_idx\":1"));
        assert!(vals[2].to_string().contains("\"update_idx\":2"));
    }

    #[test]
    fn silence_produces_gap_marker() {
        let (mut b, paths, _tmp) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), "echo a; sleep 0.7; echo b".into()],
            "gap",
        );
        b.bridge = "gap-test".into();
        let o = run_bridge(&b, &paths, None).unwrap();
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let kinds: Vec<RecordKind> = recs.iter().map(|r| r.kind).collect();
        assert_eq!(kinds.first(), Some(&RecordKind::Line));
        assert_eq!(kinds.last(), Some(&RecordKind::Line));
        let gaps: Vec<&LogRecord> = recs.iter().filter(|r| r.kind == RecordKind::Gap).collect();
        assert!(
            !gaps.is_empty() && kinds[1..kinds.len() - 1].iter().all(|k| *k == RecordKind::Gap),
            "{:#?}",
            kinds
        );
        assert_eq!(recs.len(), gaps.len() + 2, "line, gaps…, line only");
        let mut gap_seqs = Vec::new();
        for g in &gaps {
            // §6: the gap marker is {"level":"gap","idle_s":N} — never a log level
            assert_eq!(g.level, "gap", "gap record must carry level=gap");
            assert_eq!(g.raw, "", "gap marker has no raw line");
            assert!(g.ts_native.is_none(), "gap marker must not carry ts_native");
            // §4.4/W3: update_idx is NEVER present on gap records (0 omitted on the wire).
            assert_eq!(g.update_idx, 0, "gap record must carry update_idx 0: {g:?}");
            let gap_json = serde_json::to_string(g).unwrap();
            assert!(
                !gap_json.contains("update_idx"),
                "gap wire record must omit update_idx entirely: {gap_json}"
            );
            assert_eq!(g.definition_rev, "0123456789abcdef", "gap carries string definition_rev");
            let idle = g.idle_s.expect("gap record must carry idle_s");
            assert!(idle >= b.policy.heartbeat_s, "idle_s {idle} < heartbeat {}", b.policy.heartbeat_s);
            gap_seqs.push(g.seq);
        }
        // gap seqs are distinct from each other and from the line seqs
        let mut all_seqs: Vec<u64> = recs.iter().map(|r| r.seq).collect();
        all_seqs.sort_unstable();
        all_seqs.dedup();
        assert_eq!(all_seqs.len(), recs.len(), "gap seqs must be distinct");
        assert_eq!(gap_seqs.len(), gaps.len());
    }

    /// §6 gap purity: a gap marker is `{"level":"gap","idle_s":N}` with raw "", and
    /// extraction must not run on it — even a spec whose rules match the empty string may
    /// not attach a native timestamp, level, event or fields to the marker.
    #[test]
    fn gap_marker_is_eventless_even_when_spec_rules_match_empty_string() {
        let (mut b, paths, _tmp) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), "echo a; sleep 0.7; echo b".into()],
            "gap-spec",
        );
        b.bridge = "gap-spec-test".into();
        b.extraction_spec = r#"
[timestamp.empty]
regex = '(?P<stamp>)'
date_from = "run_start"

[level.empty]
regex = '^$'
default_level = "error"

[error.empty]
any_of = ['^$']
event = "ghost_event"

[event.empty]
regex = '(?P<field>)'
fields = { field = "string" }

[metric.empty]
regex = '(?P<v>)'
name = "ghost_metric"
"#
            .into();
        let o = run_bridge(&b, &paths, None).unwrap();
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let gaps: Vec<&LogRecord> = recs.iter().filter(|r| r.kind == RecordKind::Gap).collect();
        assert!(!gaps.is_empty(), "expected at least one gap marker: {recs:#?}");
        for gap in gaps {
            assert_eq!(gap.level, "gap", "gap level must stay gap");
            assert_eq!(gap.raw, "", "gap raw must stay empty");
            assert!(gap.ts_native.is_none(), "extraction attached ts_native to gap: {gap:?}");
            assert_eq!(gap.ts_source, TsSource::Ingest, "gap ts_source");
            assert!(gap.event.is_none(), "extraction attached event to gap: {gap:?}");
            assert!(gap.fields.is_empty(), "extraction attached fields to gap: {gap:?}");
            assert_eq!(gap.update_idx, 0, "gap must never carry a nonzero update_idx: {gap:?}");
            assert!(
                !serde_json::to_string(gap).unwrap().contains("update_idx"),
                "gap wire record must have no update_idx key: {gap:?}"
            );
            assert!(gap.idle_s.is_some(), "gap marker keeps idle_s");
        }
    }

    #[test]
    fn long_line_truncates_with_marker() {
        let (mut b, paths, _tmp) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), format!("printf '{}\\n'", "x".repeat(10_000))],
            "trunc",
        );
        b.bridge = "trunc-test".into();
        b.policy.max_line_bytes = 100;
        let o = run_bridge(&b, &paths, None).unwrap();
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let rec: LogRecord = serde_json::from_str(txt.lines().next().unwrap()).unwrap();
        assert!(rec.raw.contains("[truncated 9900 bytes]"), "{}", &rec.raw);
        // §6: the cap is byte-based — the kept part is exactly max_line_bytes bytes
        assert!(
            rec.raw.starts_with(&"x".repeat(100)),
            "cut must keep exactly 100 bytes, got {}",
            rec.raw.len()
        );
        assert_eq!(rec.fields["truncated"], serde_json::json!(true));
    }

    #[test]
    fn cap_line_is_byte_based_and_utf8_safe() {
        // exactly at the cap → no marker
        let (trunc, out) = cap_line(&"x".repeat(100), 100);
        assert!(!trunc);
        assert_eq!(out, "x".repeat(100));
        // cap + 1 → marker with N = 1 byte removed
        let (trunc, out) = cap_line(&"x".repeat(101), 100);
        assert!(trunc);
        assert_eq!(out, format!("{} [truncated 1 bytes]", "x".repeat(100)));
        // multibyte: 60 × "é" = 120 bytes, cap 100 → cut on a char boundary, N byte-correct
        let s = "é".repeat(60);
        assert_eq!(s.len(), 120);
        let (trunc, out) = cap_line(&s, 100);
        assert!(trunc);
        let cut = out.strip_suffix(" [truncated 20 bytes]").expect("byte-correct marker");
        assert_eq!(cut.len(), 100);
        assert_eq!(cut.chars().count(), 50);
        assert!(cut.chars().all(|c| c == 'é'));
        // a cap landing mid-character snaps down to the boundary below (101 → 100)
        let (trunc, out) = cap_line(&s, 101);
        assert!(trunc);
        let cut = out.strip_suffix(" [truncated 20 bytes]").expect("boundary snap-down");
        assert_eq!(cut.len(), 100);
    }

    #[test]
    fn missing_secret_refuses_and_never_spawns_engine() {
        let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret");
        b.bridge = "secret-test".into();
        let marker = tmp.path().join("engine-spawn-marker");
        b.launch.args = vec!["-c".into(), format!("touch {}", marker.display())];
        // both kinds of missing ref: the unified status.json shape (review E5) must list them
        // prefixed, sorted and deduped — `secret:<name>` AND `env_file:<path>`
        set_env_ref(&mut b, "API_KEY", "secret:absent_key");
        set_env_ref(&mut b, "ENV_FILE_REF", "env_file:absent.env");
        let e = run_bridge(&b, &paths, None).unwrap_err().to_string();
        assert!(
            e.contains("missing_secret: env_file:absent.env,secret:absent_key"),
            "{e}"
        );

        // refusal happens before spawn: no marker, no pid, no WAL directory or files
        assert!(!marker.exists(), "engine was spawned despite missing secret");
        assert!(!paths.dir("secret-test").join("pid").exists(), "pid file written");
        assert!(
            !paths.wal("secret-test").exists(),
            "WAL dir exists for a refused run"
        );

        let st: serde_json::Value =
            serde_json::from_slice(&std::fs::read(paths.dir("secret-test").join("status.json")).unwrap()).unwrap();
        // W8: on-disk status.json state is the exact BridgeState enum wire name — P4 can consume
        // both the status file and the StatusFrame without mapping drift.
        let enum_wire = serde_json::to_value(BridgeState::WaitingForSecret).unwrap();
        assert_eq!(enum_wire, serde_json::json!("waiting_for_secret"));
        assert_eq!(
            st["state"], enum_wire,
            "status.json state must equal the BridgeState enum wire string: {st}"
        );
        assert_eq!(st["state"], serde_json::json!("waiting_for_secret"));
        // E5 unified shape: EVERY status.json missing entry is prefixed, sorted, deduped
        assert_eq!(
            st["missing"],
            serde_json::json!(["env_file:absent.env", "secret:absent_key"]),
            "status.json missing must carry the unified prefixed shape: {st}"
        );
        // rendered argv keeps the reference, never a resolved value
        let rendered: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.rendered("secret-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(rendered["env"]["API_KEY"], "secret:absent_key");
        assert_eq!(rendered["env"]["ENV_FILE_REF"], "env_file:absent.env");
    }

    fn state_files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
        let mut hits = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let rd = std::fs::read_dir(&d).unwrap_or_else(|err| {
                panic!("state_files_containing fail-closed: read_dir {d:?} failed: {err}")
            });
            for e in rd {
                let e = e.unwrap_or_else(|err| {
                    panic!(
                        "state_files_containing fail-closed: read_dir entry in {d:?} failed: {err}"
                    )
                });
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let bytes = std::fs::read(&p).unwrap_or_else(|err| {
                        panic!("state_files_containing fail-closed: read {p:?} failed: {err}")
                    });
                    if String::from_utf8_lossy(&bytes).contains(needle) {
                        hits.push(p);
                    }
                }
            }
        }
        hits
    }

    #[test]
    fn resolved_secret_reaches_engine_and_state_keeps_only_reference() {
        let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret-ok");
        b.bridge = "secret-ok-test".into();
        set_env_ref(&mut b, "API_KEY", "secret:demo_key");
        let secret_value = "lem-resolved-secret-value";
        let secrets = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
        let received = tmp.path().join("engine-received.txt");
        b.launch.args = vec![
            "-c".into(),
            format!("printf '%s' \"$API_KEY\" > {}; echo delivered", received.display()),
        ];
        paths.persist_bundle(&b).unwrap();
        let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
        assert_eq!(o.exit_code, Some(0));

        // the engine got the resolved value, not the reference or an empty string
        assert_eq!(std::fs::read_to_string(&received).unwrap(), secret_value);

        // rendered argv and bundle carry the reference only — and no state file leaks the value
        let rendered: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.rendered("secret-ok-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(rendered["env"]["API_KEY"], "secret:demo_key");
        let bundle: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.bundle("secret-ok-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            bundle["desired"]["env"]["API_KEY"],
            "secret:demo_key",
            "bundle desired env keeps the reference (no pre_rendered after T2)"
        );
        let leaked = state_files_containing(&paths.state_root, secret_value);
        assert!(leaked.is_empty(), "plaintext secret leaked into state files: {leaked:?}");

        // the engine's stdout record is still present in WAL/artifact (value not printed here)
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].raw, "delivered");
        let wal_file = paths.wal("secret-ok-test").join(format!("{}.jsonl", o.run_id));
        assert!(wal_file.exists(), "WAL file missing for successful run");
        assert!(!std::fs::read_to_string(&wal_file).unwrap().contains(secret_value));
    }

    /// §4.4: "Values are additionally scrubbed from log records by the bridge itself,
    /// independent of whether the definition's [redact.*] rules happen to catch them."
    /// The engine still receives the resolved value in its env (proven by
    /// `resolved_secret_reaches_engine_and_state_keeps_only_reference`); its printed log
    /// records carry `[redacted]` instead, in both artifact and WAL.
    #[test]
    fn resolved_secret_printed_to_stdout_and_stderr_must_be_scrubbed_from_log_records() {
        let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret-leak");
        b.bridge = "secret-leak-test".into();
        b.policy.heartbeat_s = 3.0; // no gap: the sleeps below stay well under the heartbeat
        set_env_ref(&mut b, "API_KEY", "secret:demo_key");
        let secret_value = "lem-resolved-secret-value";
        let secrets = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
        // 3 physical lines: stdout secret line, stderr secret line, plain tail line. The short
        // sleeps make the stdout/stderr interleave deterministic: both channels are read by
        // the bridge and must be scrubbed identically, in order, never dropped.
        b.launch.args = vec![
            "-c".into(),
            "echo \"STDOUT_KEY=$API_KEY\"; sleep 0.2; echo \"STDERR_KEY=$API_KEY\" 1>&2; sleep 0.2; echo \"tail ok\"".into(),
        ];
        paths.persist_bundle(&b).unwrap();
        let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
        assert_eq!(o.exit_code, Some(0));
        assert_eq!(o.records, 3, "exact record count (stdout secret, stderr secret, tail)");

        // rendered argv / bundle still hold references only
        let rendered: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.rendered("secret-leak-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(rendered["env"]["API_KEY"], "secret:demo_key");
        let bundle: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.bundle("secret-leak-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            bundle["desired"]["env"]["API_KEY"],
            "secret:demo_key",
            "bundle desired env keeps the reference (no pre_rendered after T2)"
        );

        // §4.4 requires the bridge itself to scrub values from log records
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let wal_file = paths.wal("secret-leak-test").join(format!("{}.jsonl", o.run_id));
        assert!(wal_file.exists());
        let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
        assert!(!txt.contains(secret_value), "artifact raw leaked secret: {txt}");
        assert!(!wal_txt.contains(secret_value), "WAL raw leaked secret: {wal_txt}");
        // the records are preserved (never dropped), raw order intact, both channels carry marker
        let expected = ["STDOUT_KEY=[redacted]", "STDERR_KEY=[redacted]", "tail ok"];
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.len(), expected.len(), "secret-bearing line was dropped: {txt}");
        assert_eq!(recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
        assert_eq!(recs.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(recs[0].raw.contains("[redacted]") && recs[1].raw.contains("[redacted]"));
        let wal_recs: Vec<LogRecord> = wal_txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(wal_recs.len(), expected.len());
        assert_eq!(wal_recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
    }

    /// §6 line cap cuts THROUGH a long secret-bearing line: because scrubbing happens before
    /// cap_line, no prefix of the secret may leak and the [redacted] + [truncated N bytes]
    /// markers stay present in both artifact and WAL.
    #[test]
    fn secret_cut_by_line_cap_leaks_no_prefix_and_keeps_markers() {
        let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "secret-cap");
        b.bridge = "secret-cap-test".into();
        b.policy.heartbeat_s = 3.0;
        // §4.4 floors require max_line_bytes >= 64; the cap (66) now lands 2 bytes INTO the
        // secret's original span (offset 64), pinning that scrub happens BEFORE cap_line.
        b.policy.max_line_bytes = 76;
        set_env_ref(&mut b, "API_KEY", "secret:demo_key");
        let secret_value = "lem-resolved-secret-value";
        let secrets = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
        // raw line: 60 A's + pre-<secret>-post; secret starts at byte 64, so cap 66 cuts the
        // RAW span at "le" — a cap-before-scrub implementation would leak that prefix. The
        // scrubbed line is 60A + pre-[redacted]-post = 79 bytes -> cut at 76 removes 3.
        // 76 keeps the full [redacted] marker while still slicing the RAW secret span at
        // exactly 12 bytes — a cap-before-scrub implementation would emit needle[..12].
        b.launch.args = vec![
            "-c".into(),
            format!(
                "printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAApre-%s-post\\n' \"$API_KEY\""
            ),
        ];
        paths.persist_bundle(&b).unwrap();
        let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
        assert_eq!(o.exit_code, Some(0));
        assert_eq!(o.records, 1, "single capped line must stay one record");

        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let wal_file = paths.wal("secret-cap-test").join(format!("{}.jsonl", o.run_id));
        assert!(wal_file.exists());
        let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let wal_recs: Vec<LogRecord> = wal_txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(wal_recs.len(), 1);
        let expected = format!(
            "{}pre-[redacted]-p [truncated 3 bytes]",
            "A".repeat(60)
        );
        assert_eq!(recs[0].raw, expected, "artifact raw mismatch");
        assert_eq!(wal_recs[0].raw, expected, "WAL raw mismatch");
        assert_eq!(recs[0].fields["truncated"], serde_json::json!(true));
        // the cap intentionally slices the marker itself ("[r") — what matters is that NO
        // secret bytes survive; a half marker leaks nothing.
        assert!(recs[0].raw.starts_with(&"A".repeat(60)), "cut moved content: {}", recs[0].raw);
        assert!(recs[0].raw.contains("[redacted]") && recs[0].raw.contains("[truncated 3 bytes]"), "truncation marker lost: {}", recs[0].raw);
        // Neither the full secret nor any 12-char prefix may appear in artifact or WAL.
        for blob in [txt.as_str(), wal_txt.as_str()] {
            assert!(!blob.contains(secret_value), "secret leaked: {blob}");
            assert!(
                !blob.contains(&secret_value[..12]),
                "secret prefix leaked through cap: {blob}"
            );
        }
    }

    fn state_files_with_suffix(dir: &Path, suffix: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let rd = std::fs::read_dir(&d).unwrap_or_else(|err| {
                panic!("state_files_with_suffix fail-closed: read_dir {d:?} failed: {err}")
            });
            for e in rd {
                let e = e.unwrap_or_else(|err| {
                    panic!(
                        "state_files_with_suffix fail-closed: read_dir entry in {d:?} failed: {err}"
                    )
                });
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.to_string_lossy().ends_with(suffix) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// §4.4 T3 env_file model end-to-end through the run path: env_file keys merge into the
    /// engine env (comment/blank skipped, first wins, trailing spaces kept verbatim), an
    /// explicit secret: entry wins over the env_file value for the same key, and a value read
    /// from env_file enters the conservative scrub set -> an engine-printed env_file value is
    /// `[redacted]` in BOTH artifact and WAL with no literal anywhere in bridge state.
    #[test]
    fn env_file_values_resolved_into_engine_env_and_scrubbed_in_wal() {
        let (mut b, paths, tmp) = test_bundle("/bin/sh", vec![], "envfile-leak");
        b.bridge = "envfile-leak-test".into();
        b.policy.heartbeat_s = 3.0;
        set_env_ref(&mut b, "ENV_FILE_REF", "env_file:probe.env");
        set_env_ref(&mut b, "API_KEY", "secret:demo_key");
        let secret_value = "lem-resolved-secret-value";
        let env_file_value = "lem-env-file-value-91c2";
        let secrets = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        write_secret_file(&secrets.join("demo_key"), secret_value, 0o400);
        write_secret_file(
            &secrets.join("probe.env"),
            "# comment skipped\n\nFILE_KEY=lem-env-file-value-91c2\nFILE_KEY=second-loses\nFILE_TRAIL=kept trailing  \nAPI_KEY=from-env-file\n",
            0o600,
        );
        let received = tmp.path().join("engine-received.txt");
        b.launch.args = vec![
            "-c".into(),
            format!(
                "echo \"FILE_LINE=$FILE_KEY\"; echo \"API_LINE=$API_KEY\"; printf '%s|%s' \"$FILE_TRAIL\" \"$API_KEY\" > {}",
                received.display()
            ),
        ];
        paths.persist_bundle(&b).unwrap();
        let o = run_bridge(&b, &paths, Some(&secrets)).unwrap();
        assert_eq!(o.exit_code, Some(0));
        assert_eq!(o.records, 2, "one file-secret line + one secret line");

        // engine received merged env_file key, verbatim trailing spaces, first-wins, secret wins
        let recv = std::fs::read_to_string(&received).unwrap();
        assert_eq!(
            recv,
            format!("kept trailing  |{secret_value}"),
            "env_file merge + secret-over-env_file precedence mismatch"
        );
        assert_eq!(b.desired["env"]["ENV_FILE_REF"], "env_file:probe.env");

        // rendered argv and bundle keep references only; no state file leaks either value
        let rendered: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.rendered("envfile-leak-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(rendered["env"]["ENV_FILE_REF"], "env_file:probe.env");
        assert_eq!(rendered["env"]["API_KEY"], "secret:demo_key");
        let bundle: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.bundle("envfile-leak-test")).unwrap(),
        )
        .unwrap();
        assert_eq!(bundle["desired"]["env"]["ENV_FILE_REF"], "env_file:probe.env");
        assert!(state_files_containing(&paths.state_root, secret_value).is_empty());
        assert!(state_files_containing(&paths.state_root, env_file_value).is_empty());

        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let wal_file = paths.wal("envfile-leak-test").join(format!("{}.jsonl", o.run_id));
        assert!(wal_file.exists(), "WAL file missing for env_file run");
        let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
        for blob in [txt.as_str(), wal_txt.as_str()] {
            assert!(!blob.contains(secret_value), "secret leaked: {blob}");
            assert!(!blob.contains(env_file_value), "env_file value leaked: {blob}");
        }
        let expected = ["FILE_LINE=[redacted]", "API_LINE=[redacted]"];
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
        let wal_recs: Vec<LogRecord> = wal_txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(wal_recs.iter().map(|r| r.raw.as_str()).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn bundle_persist_roundtrip_atomic_prev() {
        let (mut b, paths, tmp) = test_bundle("/bin/true", vec![], "persist");
        b.bridge = "persist-test".into();
        paths.persist_bundle(&b).unwrap();
        let first_bytes = std::fs::read(paths.bundle("persist-test")).unwrap();

        set_env_ref(&mut b, "LEM_UNIT_KEEPALIVE", "1");
        paths.persist_bundle(&b).unwrap();
        let current_bytes = std::fs::read(paths.bundle("persist-test")).unwrap();
        assert_ne!(current_bytes, first_bytes, "second bundle must differ from the first");
        assert_eq!(
            std::fs::read(paths.bundle_prev("persist-test")).unwrap(),
            first_bytes,
            "bundle.prev.json must be byte-identical to the previous bundle.json"
        );
        let loaded = paths.load_bundle("persist-test").unwrap().unwrap();
        assert!(!loaded.degraded && loaded.degraded_marker().is_none());
        assert_eq!(loaded.bundle.desired["env"]["LEM_UNIT_KEEPALIVE"], serde_json::json!("1"));
        assert_eq!(loaded.bundle, b, "persisted bundle roundtrips exactly");
        assert_eq!(paths.load_bundle("ghost").unwrap().map(|_| ()), None);

        // atomic rename leaves no .tmp residue anywhere under bridge-state
        let tmp_files = state_files_with_suffix(&tmp.path().join("state"), ".tmp");
        assert!(tmp_files.is_empty(), "bundle persistence left .tmp residue: {tmp_files:?}");
        assert!(!paths.bundle("persist-test").with_extension("tmp").exists());
    }
}
