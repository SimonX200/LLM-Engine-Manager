//! §4.2/§6 spawn + ingest machinery: the shared prepare step (`prepare_session`) and the
//! session loop (`run_session`) used by BOTH the one-shot `run_bridge` path (`run.rs`) and the
//! §4.2 supervisor (`supervisor.rs`). Moved verbatim out of the former `lib.rs` monolith
//! (T4c move-only split) — behaviour unchanged; one implementation, no forks.

use crate::paths::BridgePaths;
use crate::render;
use crate::R;
use crate::secrets::{self, scrub_json_text, scrub_secrets};
use crate::spec::{parse_spec, CompiledSpec};
use lem_proto::{now_utc, sha256_hex, Bundle, LogRecord, RecordKind, TsSource};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// §4.2 post-reap drain grace (T4 review CRITICAL-1). After the engine child is reaped, the
/// session drains whatever the reader threads still hold from the pipes. `Disconnected` alone
/// is NOT a guarantee that this drain ends: the readers disconnect only when EVERY write-end of
/// the stdout/stderr pipes is closed, and a child that daemonized/forked a worker inheriting
/// those fds keeps a write-end open past its own exit — the readers then never see EOF and an
/// unbounded drain would spin forever (the supervisor's stop check would never run again, and
/// TERM would be useless). The drain is therefore BOUNDED: it ends at `DRAIN_GRACE` after the
/// reap, or as soon as the stop flag is observed — whichever comes first. `Disconnected` stays
/// the fast path, so a well-behaved engine adds no latency.
pub const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Test-only fault seam (T4 review W4): when the lib is compiled under `cfg(test)` — i.e.
/// ONLY for the crate's own unit-test build, NEVER the production binary — setting this to N
/// makes the Nth WAL line write fail synthetically (1-based; 0 = disabled). It exists because
/// a per-LINE WAL failure has no deterministic filesystem trigger (the file-level open failure
/// is drilled via the chmod/sabotage drills; a mid-stream chmod races), and the production
/// binary must not be pokeable — the seam compiles out entirely, no env var, no runtime
/// handle. Poked only from `src/internal_tests/session.rs`.
#[cfg(test)]
pub(crate) static SESSION_FAULT_WAL_LINE: AtomicUsize = AtomicUsize::new(0);

/// §6 `max_log_bytes` rotation holder for the per-run WAL (P2/T5).
///
/// **PIN-DECISION (the cap bounds ONE PART, not the run total):** when the current
/// part reaches `policy.max_log_bytes`, the session closes it (sync) and opens the
/// NEXT part — it never deletes or renames an existing part. Part 1 is always the
/// base name `<run_id>.jsonl` (consumers that read the base file — the verify.sh M0
/// run-record check, tooling, a first replay pass — keep working: the base remains
/// the FIRST part); rotated parts are `<run_id>.jsonl.<n>` with n = 2, 3, … in
/// creation order. Rationale: the §6 "hard cap per run with rotation" is ambiguous
/// between a shifting-rename scheme (`.jsonl` → `.1` → `.2`) and an append-numbered
/// one; append-numbered is the simplest defensible reading — rotation never rewrites
/// or removes on-disk data (crash-atomic by construction: there is no rename window),
/// the base-name contract holds, and the reader (`crate::wal`) reassembles the order
/// and enforces seq monotonicity ACROSS parts. The per-run TOTAL is left to
/// server-side GC (a later P-task); a session never deletes parts.
///
/// Slack: rotation is checked BETWEEN records, so a part may exceed the cap by at
/// most one record line (the record that crosses the cap stays in the part it
/// crossed) — every part is ≤ cap + one line, and no record is ever split.
///
/// `cap == 0` disables rotation (degenerate; the §4.4 validation floor keeps
/// production bundles at ≥ 1 MiB — `PolicyLimits::min_max_log_bytes`).
struct WalStream {
    file: std::fs::File,
    dir: PathBuf,
    run_id: String,
    /// Current part number: 1 = base `<run_id>.jsonl`; n ≥ 2 = `<run_id>.jsonl.<n>`.
    part: u32,
    /// Bytes written to the CURRENT part (record line + newline).
    bytes: u64,
    cap: u64,
    /// Set when opening the next part failed: no further part writes happen; the
    /// session fails at close-out with the first error (W4 semantics — a refused
    /// record keeps its seq but is not counted).
    dead: bool,
}

impl WalStream {
    fn open(dir: &Path, run_id: &str, cap: u64) -> std::io::Result<WalStream> {
        std::fs::create_dir_all(dir)?;
        Ok(WalStream {
            file: open_wal_part(dir, run_id, 1)?,
            dir: dir.to_path_buf(),
            run_id: run_id.to_string(),
            part: 1,
            bytes: 0,
            cap,
            dead: false,
        })
    }

    /// Write ONE record line, rotating to a new part first when the current part has
    /// reached the cap. A rotation failure marks the stream dead and returns the
    /// error; a plain write failure returns the error and leaves the stream usable
    /// (W4 fault-seam semantics: first error wins, the session fails at close-out).
    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        if self.dead {
            return Err(std::io::Error::other(
                "WAL part rotation failed earlier — record not persisted",
            ));
        }
        if self.cap > 0 && self.bytes >= self.cap {
            if let Err(e) = self.rotate() {
                self.dead = true;
                return Err(e);
            }
        }
        // T5 review: a FAILED writeln! can leave PARTIAL bytes in the stream (ENOSPC/EIO).
        // Continuing would later append behind a half-line and mint a corrupt concatenated
        // record that readers hard-error on — so ANY write error kills the stream. The
        // first error still wins upstream (wal_errs), and the failed line is not counted.
        if let Err(e) = writeln!(self.file, "{line}") {
            self.dead = true;
            return Err(e);
        }
        self.bytes += line.len() as u64 + 1;
        Ok(())
    }

    /// Close the current part (sync) and open the next one. On ANY failure the
    /// stream state is unchanged (the caller marks it dead).
    fn rotate(&mut self) -> std::io::Result<()> {
        // The part being rotated is complete by construction (a record is never
        // split across parts): sync it so the rotated part is as durable as the
        // session's close-out sync would make it. fsync/power-loss is still out of
        // scope (§4.2) — this bounds the loss window, it does not promise it away.
        self.file.sync_all()?;
        let next = self.part + 1;
        let file = open_wal_part(&self.dir, &self.run_id, next)?;
        self.file = file;
        self.part = next;
        self.bytes = 0;
        Ok(())
    }

    /// Durability close-out (T4 W4): sync the CURRENT part before the session is
    /// reported done. Rotated parts were synced at rotation time.
    fn sync(&mut self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}

/// Open WAL part `no` (1 = the base `<run_id>.jsonl`, n ≥ 2 = `<run_id>.jsonl.<n>`)
/// append + O_NOFOLLOW — the single NOFOLLOW mechanism every bridge write site
/// shares (T4 W5): a planted symlink at a part path is refused (ELOOP) instead of
/// redirected at a victim.
fn open_wal_part(dir: &Path, run_id: &str, no: u32) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let name = if no == 1 {
        format!("{run_id}.jsonl")
    } else {
        format!("{run_id}.jsonl.{no}")
    };
    std::fs::File::options()
        .create(true)
        .append(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(dir.join(name))
}

/// §6 line cap: BYTE-based and UTF-8-safe. A line longer than `max_line_bytes` is cut at the
/// largest char boundary ≤ the cap (never mid-character), and the marker reports the number of
/// bytes removed. Returns `(truncated, raw)`.
pub(crate) fn cap_line(raw_full: &str, max_line_bytes: usize) -> (bool, String) {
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
    // T4 W5: O_NOFOLLOW — a planted symlink at rendered.argv.json is refused (ELOOP →
    // PrepareError::Failed → the supervisor's fatal arm), never written through.
    crate::fsutil::safe_write(
        &rendered_path,
        &serde_json::to_vec_pretty(&serde_json::json!({
            "run_id": run_id, "exe": rendered.exe, "args": rendered.args, "cwd": rendered.cwd,
            "env": rendered.env_refs, "bundle_sha256": b.content_sha256(),
        }))
        .map_err(|e| PrepareError::Failed(format!("serialize rendered.argv.json: {e}")))?,
        0o600,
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
    /// Records PERSISTED to the WAL. A line whose write failed is NOT counted (T4 W4 — the
    /// WAL is the session's durable truth: `records` reports what hit the file, never more);
    /// its seq slot is still assigned (gap/dedup semantics stay monotonic), it simply is not
    /// reported as persisted. A session with ANY WAL write/sync error fails (Err) instead of
    /// returning this outcome, so the supervisor's fatal arm catches it.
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
    // O_NOFOLLOW (T4 W5): a planted symlink at the per-run WAL path is refused (ELOOP) instead
    // of redirected at a victim — the SAME mechanism the crate already uses for every other
    // state write (bundle_store temps, the supervisor/apply locks), one mechanism, documented.
    // §6 cap (P2/T5): `WalStream` enforces `policy.max_log_bytes` per PART by rotating to
    // numbered parts — see its PIN-DECISION docs.
    let mut wal = WalStream::open(&wal_dir, run_id, b.policy.max_log_bytes).map_err(|e| {
        let _ = child.kill();
        let _ = child.wait();
        format!("open WAL for {run_id}: {e}")
    })?;
    let mut artifact: Vec<u8> = Vec::new();
    let mut seq: u64 = 0;
    // records = WAL-PERSISTED count only (T4 W4): a failed line keeps its seq but is not
    // counted. `wal_errs` keeps the FIRST write/sync error; `wal_writes` counts write
    // ATTEMPTS (drives the cfg(test) fault seam).
    let mut records: u64 = 0;
    let mut wal_errs: Option<std::io::Error> = None;
    let mut wal_writes: u64 = 0;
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
        // WAL: own persistence (§4.2) — T4 W4: the old `let _ = writeln!` swallowed per-line
        // errors and counted the record anyway (phantom records: the WAL is the durable truth,
        // so only what HIT THE FILE may be reported). First error wins; the session fails
        // AFTER the normal reap bookkeeping once any WAL error is seen (below), so the
        // supervisor's fatal arm writes a terminal status.
        wal_writes += 1;
        #[cfg(test)]
        let faulted = SESSION_FAULT_WAL_LINE.load(Ordering::SeqCst) == wal_writes as usize;
        #[cfg(not(test))]
        let faulted = false;
        if faulted {
            if wal_errs.is_none() {
                wal_errs = Some(std::io::Error::other(
                    "fault injection: WAL line write refused",
                ));
            }
        } else {
            // WalStream enforces the §6 cap per part (rotation) and keeps the W4
            // contract: a refused line keeps its seq but is never counted.
            match wal.write_line(&line) {
                Ok(()) => records += 1,
                Err(e) => {
                    if wal_errs.is_none() {
                        wal_errs = Some(e);
                    }
                }
            }
        }
        if collect_artifact {
            // the in-memory artifact copy is the CLI one-shot's publish buffer — its failure
            // is not a session failure (the WAL is the durable truth).
            let _ = writeln!(artifact, "{line}");
        }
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
                // session end. `Disconnected` is the fast path — but NOT a guarantee: a child
                // that daemonized/forked a worker inheriting the pipe write-ends keeps them
                // open past its own exit, so the readers never EOF (T4 CRITICAL-1). The drain
                // is therefore bounded: `DRAIN_GRACE` after the reap, or the stop flag, ends
                // it (see `DRAIN_GRACE`).
                let reaped_at = Instant::now();
                loop {
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(buf) => handle_physical!(buf),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if reaped_at.elapsed() > DRAIN_GRACE {
                                break;
                            }
                            if let Some(flag) = stop {
                                if flag.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                        }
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
    // Durability close-out (T4 W4): sync the WAL contents before the session is reported
    // done — a sync failure is a WAL persistence failure like any other. The child is fully
    // reaped by this point, so failing here orphans nothing. Rotated parts were synced at
    // rotation time (P2/T5); this syncs the CURRENT part.
    if let Err(e) = wal.sync() {
        if wal_errs.is_none() {
            wal_errs = Some(e);
        }
    }
    if let Some(e) = wal_errs {
        return Err(format!("WAL persistence failed for {run_id}: {e}").into());
    }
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

#[cfg(test)]
#[path = "internal_tests/session.rs"]
mod internal_tests;
