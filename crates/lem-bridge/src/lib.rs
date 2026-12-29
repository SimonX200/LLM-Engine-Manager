//! lem-bridge — bundle persistence (§4.4), line reader with ingest ordering (§6), declarative
//! extraction (§7 subset), spawn/supervise (§4.2). Depends on NO server crate — only lem-proto
//! (§4.6/§19). All engine behaviour comes from the bundle; there is no engine knowledge here
//! (§10/§11): grep this file for engine names and find none.
use lem_proto::{now_utc, sha256_hex, Bundle, LogRecord, RecordKind, TsSource};
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

// ---------------------------------------------------------------- extraction spec (§7 subset)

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
                .map(|n| Ok((n.clone(), Regex::new(&spec.timestamp[n].regex)?, spec.timestamp[n].clone())))
                .collect::<R<Vec<_>>>()?,
            levels: sorted(&spec.level)
                .into_iter()
                .map(|n| Ok((n.clone(), Regex::new(&spec.level[n].regex)?, spec.level[n].clone())))
                .collect::<R<Vec<_>>>()?,
            errors: sorted(&spec.error)
                .into_iter()
                .map(|n| {
                    let r = &spec.error[n];
                    Ok((
                        n.clone(),
                        r.any_of.iter().map(|p| Regex::new(p)).collect::<Result<_, _>>()?,
                        r.unless.iter().map(|p| Regex::new(p)).collect::<Result<_, _>>()?,
                        r.event.clone(),
                    ))
                })
                .collect::<R<Vec<_>>>()?,
            events: sorted(&spec.event)
                .into_iter()
                .map(|n| Ok((n.clone(), Regex::new(&spec.event[n].regex)?, spec.event[n].clone())))
                .collect::<R<Vec<_>>>()?,
            metrics: sorted(&spec.metric)
                .into_iter()
                .map(|n| Ok((n.clone(), Regex::new(&spec.metric[n].regex)?, spec.metric[n].clone())))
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
    let spec: ExtractSpec = toml::from_str(toml_text)?;
    CompiledSpec::compile(&spec)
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

pub struct BridgePaths {
    pub state_root: PathBuf,
}
impl BridgePaths {
    pub fn dir(&self, name: &str) -> PathBuf {
        self.state_root.join("bridges").join(name)
    }
    pub fn bundle(&self, name: &str) -> PathBuf {
        self.dir(name).join("bundle.json")
    }
    pub fn bundle_prev(&self, name: &str) -> PathBuf {
        self.dir(name).join("bundle.prev.json")
    }
    pub fn rendered(&self, name: &str) -> PathBuf {
        self.dir(name).join("rendered.argv.json")
    }
    pub fn wal(&self, name: &str) -> PathBuf {
        self.dir(name).join("wal")
    }

    /// load the persisted bundle (boot path, §4.4 boot policy). None = never provisioned.
    pub fn load_bundle(&self, name: &str) -> R<Option<Bundle>> {
        let p = self.bundle(name);
        if !p.exists() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&std::fs::read(p)?)?))
    }

    /// atomic write + rename; rotate the old copy to bundle.prev.json (§4.4)
    pub fn persist_bundle(&self, b: &Bundle) -> R<()> {
        let d = self.dir(&b.bridge);
        std::fs::create_dir_all(d.join("wal"))?;
        let cur = self.bundle(&b.bridge);
        if cur.exists() {
            std::fs::copy(&cur, self.bundle_prev(&b.bridge))?;
        }
        let bytes = serde_json::to_vec_pretty(b)?;
        let tmp = cur.with_extension("tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.flush()?;
            f.sync_all()?; // fsync before rename (§4.4 atomic write)
        }
        std::fs::rename(&tmp, &cur)?;
        Ok(())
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

/// Resolve env: `secret:<name>` references resolved ONLY from the read-only secrets dir (§4.4);
/// a missing secret is a refusal, never an empty string.
pub fn resolve_env(
    env: &BTreeMap<String, String>,
    secrets_dir: Option<&Path>,
) -> std::result::Result<BTreeMap<String, String>, Vec<String>> {
    let mut out = BTreeMap::new();
    let mut missing = Vec::new();
    for (k, v) in env {
        if let Some(name) = v.strip_prefix("secret:") {
            let p = secrets_dir.map(|d| d.join(name));
            match p {
                Some(p) if p.exists() => {
                    let val = std::fs::read_to_string(p).unwrap_or_default();
                    out.insert(k.clone(), val.trim_end().to_string());
                }
                _ => missing.push(name.to_string()),
            }
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(missing)
    }
}

pub fn run_bridge(
    b: &Bundle,
    paths: &BridgePaths,
    secrets_dir: Option<&Path>,
) -> R<RunOutcome> {
    let spec = parse_spec(&b.extraction_spec)?;
    let run_start = Instant::now();
    let run_date = now_utc()[..10].to_string();
    let run_id = format!(
        "{}-{}",
        b.bridge,
        &sha256_hex(format!("{:?}", std::time::SystemTime::now()).as_bytes())[..10]
    );

    // rendered argv + redaction of secret references (§4.4: references, never values)
    let rendered = paths.rendered(&b.bridge);
    std::fs::create_dir_all(rendered.parent().unwrap())?;
    std::fs::write(
        &rendered,
        serde_json::to_vec_pretty(&serde_json::json!({
            "run_id": run_id, "exe": b.exe, "args": b.args, "cwd": b.cwd, "env": b.env,
            "bundle_sha256": b.content_sha256(),
        }))?,
    )?;

    let env = match resolve_env(&b.env, secrets_dir) {
        Ok(e) => e,
        Err(missing) => {
            // waiting_for_secret, not a crash loop (§4.4)
            let status = paths.dir(&b.bridge).join("status.json");
            std::fs::write(
                &status,
                serde_json::to_vec_pretty(&serde_json::json!({
                    "state": "waiting_for_secret", "missing": missing, "at": now_utc()
                }))?,
            )?;
            return Err(format!("missing_secret: {}", missing.join(",")).into());
        }
    };

    if b.start_delay_s > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(b.start_delay_s));
    }
    let mut child: Child = Command::new(&b.exe)
        .args(&b.args)
        .current_dir(&b.cwd)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {} failed: {e}", b.exe))?;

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
    std::fs::create_dir_all(&wal_dir)?;
    let mut wal = std::fs::File::options()
        .create(true)
        .append(true)
        .open(wal_dir.join(format!("{run_id}.jsonl")))?;
    let mut artifact: Vec<u8> = Vec::new();
    let mut seq: u64 = 0;
    let mut records: u64 = 0;
    let mut last_emit = Instant::now();
    let hb = Duration::from_secs_f64(b.heartbeat_s.max(0.2));

    let mut emit = |bytes: &[u8], kind: RecordKind, seq_v: u64, idle_s: Option<f64>| {
        let raw_full = String::from_utf8_lossy(bytes).to_string();
        let (truncated, raw) = cap_line(&raw_full, b.max_line_bytes);
        let raw = raw.strip_suffix('\n').unwrap_or(&raw).to_string();
        let (ts_native, ts_source, mut level, event, mut fields) = spec.ingest(&raw, &run_date);
        if kind == RecordKind::Gap {
            // §6: a gap marker is `{"level":"gap","idle_s":N}` — never a log level.
            level = "gap".into();
        }
        if truncated {
            fields.insert("truncated".into(), serde_json::json!(true));
        }
        let rec = LogRecord {
            run_id: run_id.clone(),
            engine_id: b.bridge.clone(),
            config_rev: b.config_rev.clone(),
            definition_rev: b.definition_rev,
            seq: seq_v,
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
        let _ = writeln!(artifact, "{line}"); // what the harness will publish as artifact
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
            let mut first = true;
            if s.contains(&b'\r') {
                for p in s.split(|x| *x == b'\r') {
                    if p.is_empty() {
                        continue; // trailing \r or "a\r\n" — no empty record (§6.1)
                    }
                    emit(
                        p,
                        if first { RecordKind::Line } else { RecordKind::Update },
                        seq_now,
                        None,
                    );
                    first = false;
                }
            } else {
                emit(s, RecordKind::Line, seq_now, None);
            }
            last_emit = Instant::now();
        }};
    }

    loop {
        match rx.recv_timeout(hb) {
            Ok(buf) => handle_physical!(buf),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let idle = last_emit.elapsed().as_secs_f64();
                if idle >= b.heartbeat_s {
                    seq += 1;
                    emit(b"", RecordKind::Gap, seq, Some((idle * 10.0).round() / 10.0));
                    last_emit = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(buf) = rx.try_recv() {
            handle_physical!(buf);
        }
        if child.try_wait().ok().flatten().is_some() && rx.recv().is_err() {
            break; // child gone and channel drained
        }
        while let Ok(buf) = rx.try_recv() {
            handle_physical!(buf);
        }
    }
    let status = child.wait()?;
    let exit_code = status.code();
    let crash_class = if status.success() {
        "ok"
    } else if status.signal().is_some() {
        "signal"
    } else {
        "error_exit"
    };
    wal.flush()?;
    Ok(RunOutcome {
        run_id,
        records,
        exit_code,
        crash_class: crash_class.to_string(),
        artifact_bytes: artifact,
    })
}

// ---------------------------------------------------------------- tests (fixture-driven, §17.6)

#[cfg(test)]
mod tests {
    use super::*;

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
    fn error_rule_fires_but_unless_excuses() {
        let s = samples();
        let (_, _, lv, ev, _) = spec().ingest(&s[3], "2026-12-29");
        assert_eq!(lv, "error");
        assert_eq!(ev.as_deref(), Some("oom"));
        // the trap line from the real log: contains "error" but is not one
        let (_, _, lv, ev, _) = spec().ingest(&s[4], "2026-12-29");
        assert_ne!(lv, "error");
        assert!(ev.is_none());
        // WARNING maps via value_map
        let (_, _, lv, _, _) = spec().ingest(&s[5], "2026-12-29");
        assert_eq!(lv, "warn");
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

    fn test_bundle(exe: &str, args: Vec<String>, tag: &str) -> (Bundle, BridgePaths) {
        let root = std::env::temp_dir().join(format!("lem-br-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let b = Bundle {
            bridge: "unit-test".into(),
            definition: "unit-def".into(),
            definition_rev: 1,
            config_rev: "deadbeefdeadbeef".into(),
            model: "test".into(),
            model_sha256: "0".into(),
            exe: exe.into(),
            args,
            cwd: "/".into(),
            env: BTreeMap::new(),
            extraction_spec: spec_toml(),
            start_delay_s: 0.0,
            heartbeat_s: 0.3,
            max_line_bytes: 4096,
        };
        (b, BridgePaths { state_root: root })
    }

    #[test]
    fn cr_rewrites_share_one_seq_as_updates() {
        let (mut b, paths) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), "printf 'load: 1%%\\rload: 2%%\\rload: 3%%\\n'".into()],
            "cr",
        );
        b.bridge = "cr-test".into();
        let o = run_bridge(&b, &paths, None).unwrap();
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let lines: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].seq, lines[1].seq); // §6.1: one line, many updates
        assert_eq!(lines[0].kind, RecordKind::Line);
        assert_eq!(lines[1].kind, RecordKind::Update);
        assert_eq!(lines[2].kind, RecordKind::Update);
        assert_eq!(lines[2].raw, "load: 3%");
    }

    #[test]
    fn silence_produces_gap_marker() {
        let (mut b, paths) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), "echo a; sleep 0.7; echo b".into()],
            "gap",
        );
        b.bridge = "gap-test".into();
        let o = run_bridge(&b, &paths, None).unwrap();
        let txt = String::from_utf8_lossy(&o.artifact_bytes).to_string();
        let recs: Vec<LogRecord> = txt.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let gaps: Vec<&LogRecord> = recs.iter().filter(|r| r.kind == RecordKind::Gap).collect();
        assert!(
            !gaps.is_empty(),
            "{:#?}",
            recs.iter().map(|r| r.kind).collect::<Vec<_>>()
        );
        for g in gaps {
            // §6: the gap marker is {"level":"gap","idle_s":N} — never a log level
            assert_eq!(g.level, "gap", "gap record must carry level=gap");
            assert!(g.idle_s.is_some(), "gap record must carry idle_s");
        }
    }

    #[test]
    fn long_line_truncates_with_marker() {
        let (mut b, paths) = test_bundle(
            "/bin/sh",
            vec!["-c".into(), format!("printf '{}\\n'", "x".repeat(10_000))],
            "trunc",
        );
        b.bridge = "trunc-test".into();
        b.max_line_bytes = 100;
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
    fn missing_secret_refuses_never_empty() {
        let (mut b, paths) = test_bundle("/bin/true", vec![], "secret");
        b.bridge = "secret-test".into();
        b.env.insert("API_KEY".into(), "secret:absent_key".into());
        let e = run_bridge(&b, &paths, None).unwrap_err().to_string();
        assert!(e.contains("missing_secret: absent_key"), "{e}");
        let st: serde_json::Value =
            serde_json::from_slice(&std::fs::read(paths.dir("secret-test").join("status.json")).unwrap()).unwrap();
        assert_eq!(st["state"], "waiting_for_secret");
    }

    #[test]
    fn bundle_persist_roundtrip_atomic_prev() {
        let (mut b, paths) = test_bundle("/bin/true", vec![], "persist");
        b.bridge = "persist-test".into();
        paths.persist_bundle(&b).unwrap();
        b.env.insert("LEM_UNIT_KEEPALIVE".into(), "1".into());
        paths.persist_bundle(&b).unwrap();
        let loaded = paths.load_bundle("persist-test").unwrap().unwrap();
        assert_eq!(loaded.env["LEM_UNIT_KEEPALIVE"], "1");
        assert!(paths.bundle_prev("persist-test").exists());
        assert_eq!(paths.load_bundle("ghost").unwrap().map(|_| ()), None);
    }
}
