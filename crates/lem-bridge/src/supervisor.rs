//! §4.2 supervised lifecycle — the piece that turns the shared session machinery into a
//! long-running per-engine supervisor: single-instance `supervisor.lock`, the §4.4
//! validate-before-apply boot gate, the `waiting_for_secret` retry loop (a wait, never a
//! crash loop), spawn/restart with backoff and quick-crash classification, SIGTERM/SIGINT
//! drain (forward TERM → wait `drain_timeout_s` → KILL), `engine.pid` bookkeeping with
//! `pid_match` re-adoption of an engine this bridge did not start, and `status.json`
//! transitions on every state change (wire names from `BridgeState` + the identity block
//! pid/run_id/generation/bundle_sha256/degraded).
//!
//! The session itself (spawn → reader threads → §6 ordering → §4.4 scrub → WAL → reap) is
//! NOT owned here: `crate::prepare_session` + `crate::run_session` are the single
//! implementation shared with the one-shot `run_bridge` path and the `lem-bridge run --once`
//! door (T4b: one implementation, no forks). The `lem` CLI's `bridge run` stays an in-process
//! one-shot as today — the split is deliberate until T8's transport push (see §19.2 and the
//! crate manifest note).
//!
//! WAL durability scope (P2/T5): the session's WAL writes are unbuffered `std::fs::File`
//! writes — every record hits the syscall layer as it is ingested — so per-record durability
//! against a BRIDGE crash (SIGKILL) already holds: a killed supervisor loses at most the
//! record being ingested, never a phantom or a torn complete record (drilled by
//! `kill9_mid_stream_leaves_no_phantom_records`). fsync/power-loss durability is explicitly
//! NOT promised here (§4.2 scope): the page cache carries the loss window, and the WAL
//! reader (`crate::wal`) tolerates a torn final line while refusing everything else.
//! `policy.max_log_bytes` bounds each PART via rotation to numbered parts (see
//! `session::WalStream`'s PIN-DECISION); the per-run total is left to server-side GC.
//!
//! Exit codes (bridge-local §12.5-style mapping):
//! - `0` clean drain stop (SIGTERM/SIGINT observed, engine drained) or a successful one-shot
//! - `1` fatal runtime stop: crash-loop park, spawn/IO failure, prepare refusal
//! - `2` usage error, or the bundle refused by the boot validation gate (§12.5: bundle_invalid)
//! - `3` precondition: another supervisor holds `supervisor.lock`, no persisted bundle,
//!    adoption `pid_match` mismatch, or `stop`/`status` with nothing to act on

use crate::validate::{join_reports, validate_bundle, PolicyLimits};
use crate::{prepare_session, run_session, BridgePaths, PrepareError, SessionEvent, SessionRequest};
use lem_proto::{now_utc, BridgeState, Bundle};
use std::cell::Cell;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// §4.2 crash classification floor — PINNED constant, not policy: a session that survives
/// less than this is a "quick crash", the only kind that counts toward `crash_loop_limit`.
/// An engine that stays up this long proved itself; its exit (even a failed one) resets the
/// consecutive-quick-crash counter, so a flaky-but-long run can never park the bridge.
pub const CRASH_QUICK_S: f64 = 10.0;

/// See the module docs for the full table.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FATAL: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_PRECONDITION: i32 = 3;

/// Arguments for `run`, parsed by the composition root (`src/main.rs`) — this module holds
/// no argv logic.
pub struct RunArgs {
    pub state_root: PathBuf,
    pub bridge: String,
    pub secrets_dir: Option<PathBuf>,
    /// `--once`: ONE session through the shared machinery, then exit (no supervision loop).
    pub once: bool,
}

/// SIGTERM/SIGINT disposition: the handler only flips this flag — a single atomic store is
/// async-signal-safe by construction. Every supervisor wait is stop-aware and polls at
/// ≤100 ms, so reaction time is bounded regardless of syscall interruption (SA_RESTART is
/// set; nothing depends on EINTR).
static STOP: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------- signals

unsafe extern "C" fn on_stop_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// rustix 1.x has no signal-disposition API (its `process` feature covers kill/Signal only),
/// so disposition goes through libc — already resolved in the workspace lock graph.
///
/// T4 review: the return of `sigaction` is CHECKED — a supervisor that silently failed to
/// install its disposition would ignore TERM entirely (the stop door would be useless), so
/// setup fails loudly with the errno message instead of running half-armed.
fn install_stop_handlers() -> std::io::Result<()> {
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        let handler: unsafe extern "C" fn(libc::c_int) = on_stop_signal;
        act.sa_sigaction = handler as libc::sighandler_t;
        act.sa_flags = libc::SA_RESTART;
        // explicit empty mask (T4 review: state the intent — no extra signals blocked while
        // handling — instead of relying on the zeroed bytes being an empty set).
        if libc::sigemptyset(&mut act.sa_mask) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for sig in [libc::SIGTERM, libc::SIGINT] {
            if libc::sigaction(sig, &act, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Sleep in ≤50 ms slices, abortable by STOP. Returns true when STOP was observed (the
/// caller then takes its clean-exit path). Used for the waiting_for_secret retry cadence,
/// restart backoff, and post-adoption breaths.
fn stop_aware_sleep(d: Duration) -> bool {
    let deadline = Instant::now() + d;
    while Instant::now() < deadline {
        if stop_requested() {
            return true;
        }
        std::thread::sleep((deadline - Instant::now()).min(Duration::from_millis(50)));
    }
    stop_requested()
}

// ---------------------------------------------------------------- single instance + pid files

/// Single-instance guard (§4.2): `supervisor.lock` flock LOCK_EX|LOCK_NB, held for the
/// process lifetime (released on exit/crash). On Linux EWOULDBLOCK == EAGAIN and rustix
/// normalizes both to `ErrorKind::WouldBlock` — that IS the "already running" signal; any
/// other error is fatal. The fd (and thus the lock) drops when the returned File drops.
fn acquire_single_instance_lock(dir: &Path) -> std::io::Result<std::fs::File> {
    let path = dir.join("supervisor.lock");
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)?;
    rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    Ok(f)
}

/// Read a pid file (`engine.pid` / `supervisor.pid`); `None` when absent or unparseable.
fn read_pid_file(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// `supervisor.pid` — the `stop` subcommand's address book. Removed on every clean exit
/// (Drop); a SIGKILLed supervisor leaves it behind, and `stop` then finds a dead pid and
/// reports "not running" rather than signalling a stranger.
struct PidFileGuard(PathBuf);
impl PidFileGuard {
    fn create(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join("supervisor.pid");
        // T4 W5: O_NOFOLLOW — a planted symlink here is refused (ELOOP), never written through.
        crate::fsutil::safe_write(&path, format!("{}\n", std::process::id()).as_bytes(), 0o600)?;
        Ok(PidFileGuard(path))
    }
}

/// T4 W5 boot gate: none of the bridge's own state files may be a planted symlink — the
/// supervisor REFUSES to run rather than write through one (or leave a reader following it).
/// `checked_bridge_dir` already guards the directory components (bridges/, bridges/<name>/,
/// wal/); this covers the FILES inside the bridge dir. Every write site also carries its own
/// O_NOFOLLOW (W5); this gate makes the refusal early, loud and uniform.
fn refuse_symlinked_state_files(dir: &Path) -> std::io::Result<()> {
    for name in ["supervisor.pid", "status.json", "engine.pid", "rendered.argv.json"] {
        crate::fsutil::reject_symlink(&dir.join(name))?;
    }
    Ok(())
}
impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ---------------------------------------------------------------- process liveness + adoption

fn send_signal(pid: u32, sig: rustix::process::Signal) {
    if let Some(p) = rustix::process::Pid::from_raw(pid as i32) {
        let _ = rustix::process::kill_process(p, sig);
    }
}

/// kill -0 liveness. A zombie answers kill -0 but is logically dead — the /proc state 'Z'
/// check decides (an adopted engine can be parented to a non-reaping process; its pid slot
/// is gone the moment it zombies). EPERM = exists but not ours to signal → alive
/// (conservative: never spawn a duplicate on uncertainty).
fn pid_alive(pid: u32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // field 2 (comm) may contain spaces/parens — the state is the first token AFTER the
        // last ')'.
        if let Some((_pid_comm, rest)) = stat.rsplit_once(')') {
            if rest.split_whitespace().next() == Some("Z") {
                return false;
            }
        }
    }
    let Some(p) = rustix::process::Pid::from_raw(pid as i32) else {
        return false;
    };
    match rustix::process::test_kill_process(p) {
        Ok(()) => true,
        // rustix::io::Result carries rustix's `Errno` (raw_os_error() -> i32, not Option)
        Err(e) if e.raw_os_error() == libc::ESRCH => false,
        Err(_) => true,
    }
}

/// /proc/<pid>/cmdline as one space-joined string (NUL separators), for pid_match checks.
fn cmdline_of(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Boot adoption (§4.2 `pid_match` re-adoption): an engine this bridge did not start but
/// must not duplicate. `engine.pid` is the bridge's OWN record of the engine it spawned —
/// after a supervisor crash or host reboot the engine may legitimately still be running
/// (PLAN-02 exit #2), so a live recorded pid is adopted; a live pid whose cmdline
/// contradicts `pid_match` (or whose cmdline is unreadable, so identity cannot be
/// verified) is a precondition refusal that leaves the process ALONE; a dead (or
/// unparseable) record is stale residue and is removed.
enum Adoption {
    /// nothing to adopt (no record, or dead/unparseable — any residue was removed):
    /// proceed to spawn fresh sessions
    Fresh,
    /// alive pid contradicts pid_match (or cmdline unreadable): refuse, leave it alive
    Mismatch,
    /// alive pid adopted (cmdline matched pid_match, or no pid_match and the record is the
    /// bridge's own)
    Adopted(u32),
}

fn adoption_check(dir: &Path, b: &Bundle) -> Adoption {
    let pid_path = dir.join("engine.pid");
    let Some(pid) = read_pid_file(&pid_path) else {
        // absent, or unparseable residue — either way nothing verifiable to adopt
        let _ = std::fs::remove_file(&pid_path);
        return Adoption::Fresh;
    };
    if !pid_alive(pid) {
        let _ = std::fs::remove_file(&pid_path);
        return Adoption::Fresh;
    }
    match b.launch.pid_match.as_deref() {
        Some(pm) => match cmdline_of(pid) {
            Some(cmd) if cmd.contains(pm) => Adoption::Adopted(pid),
            // contradicted OR cmdline unreadable — identity unverifiable, never adopt blindly
            _ => Adoption::Mismatch,
        },
        // No pid_match: trust the bridge's own pid record rather than risk a duplicate
        // spawn (port/GPU conflicts). pid_match exists to VERIFY adoption (§4.3); without
        // it the record itself is the evidence.
        None => Adoption::Adopted(pid),
    }
}

/// Watch an adopted (non-child) engine: poll kill -0; on STOP forward TERM, wait
/// `drain_timeout`, then KILL — the same §4.2 drain contract a spawned session gets from
/// `run_session`'s stop watch.
enum AdoptedEnd {
    /// STOP observed; the adopted engine was drained (TERM, or KILL after the deadline)
    Drained,
    /// the engine exited on its own — the supervisor takes over with a fresh session
    Exited,
}

fn monitor_adopted(
    pid: u32,
    drain_timeout: Duration,
    status: &StatusWriter,
    generation: u64,
) -> AdoptedEnd {
    let mut term_sent = false;
    let mut drain_deadline: Option<Instant> = None;
    let mut kill_deadline: Option<Instant> = None;
    loop {
        if stop_requested() {
            if !term_sent {
                term_sent = true;
                drain_deadline = Some(Instant::now() + drain_timeout);
                send_signal(pid, rustix::process::Signal::TERM);
                status.write(
                    BridgeState::Draining,
                    Some(pid),
                    None,
                    generation,
                    serde_json::json!({}),
                );
            } else if let Some(dl) = drain_deadline {
                if kill_deadline.is_none() && Instant::now() >= dl {
                    kill_deadline = Some(Instant::now() + Duration::from_secs(2));
                    send_signal(pid, rustix::process::Signal::KILL);
                } else if let Some(kd) = kill_deadline {
                    if Instant::now() >= kd {
                        // KILL sent and a 2 s hold-off expired (uninterruptible/zombie edge)
                        // — best effort: treat as drained rather than spin forever.
                        return AdoptedEnd::Drained;
                    }
                }
            }
        }
        if !pid_alive(pid) {
            return if term_sent {
                AdoptedEnd::Drained
            } else {
                AdoptedEnd::Exited
            };
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------- status.json

/// status.json transitions (§4.2): wire state names from `BridgeState` + the identity block
/// (pid/run_id/generation/bundle_sha256/degraded), plus state-specific `missing`
/// (waiting_for_secret, unified prefixed shape) or `detail` (human-readable reason). The
/// file is observability — the WAL and the bundle remain the durable truth.
struct StatusWriter<'a> {
    dir: &'a Path,
    bridge: &'a str,
    bundle_sha256: String,
    degraded: bool,
}

impl StatusWriter<'_> {
    fn write(
        &self,
        state: BridgeState,
        pid: Option<u32>,
        run_id: Option<&str>,
        generation: u64,
        extra: serde_json::Value,
    ) {
        let mut doc = serde_json::json!({
            "state": state,
            "at": now_utc(),
            "bridge": self.bridge,
            "bundle_sha256": self.bundle_sha256,
            "pid": pid,
            "run_id": run_id,
            "generation": generation,
            "degraded": self.degraded,
        });
        if let Some(obj) = extra.as_object() {
            if let Some(doc) = doc.as_object_mut() {
                for (k, v) in obj {
                    doc.insert(k.clone(), v.clone());
                }
            }
        }
        let written = serde_json::to_vec_pretty(&doc)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                // T4 W2: atomic tmp+rename — readers (`lem-bridge status`, drills) must never
                // observe an empty or half-written status.json.
                crate::fsutil::atomic_write(&self.dir.join("status.json"), &bytes)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            eprintln!("lem-bridge: status.json write failed: {e}");
        }
    }
}

/// Terminal `stopped` status for ANY fatal exit after the StatusWriter exists (T4 W3): one
/// helper so the prepare-refusal arm and the session-fatal arm cannot drift. `last_pid == 0`
/// means no engine was ever spawned for this attempt — report `pid: null`, never a misleading
/// 0. `run_id` rides along when the caller has one (the session-fatal arm always does; a
/// prepare refusal never got far enough to mint one).
fn fatal_status(
    status: &StatusWriter,
    last_pid: u32,
    run_id: Option<&str>,
    generation: u64,
    msg: &str,
) {
    status.write(
        BridgeState::Stopped,
        if last_pid == 0 { None } else { Some(last_pid) },
        run_id,
        generation,
        serde_json::json!({"detail": msg}),
    );
}

// ---------------------------------------------------------------- entry points

/// Dispatch for the `run` subcommand (the composition root calls exactly this).
pub fn run(args: &RunArgs) -> i32 {
    if args.once {
        run_once(args)
    } else {
        supervise(args)
    }
}

/// `--once`: ONE session through the shared machinery (`run_bridge` = boot gate + prepare +
/// session), then exit — the binary-local twin of the CLI's in-process `bridge run`. Still
/// takes the single-instance lock: a one-shot must not race a running supervisor's engine.
fn run_once(args: &RunArgs) -> i32 {
    let paths = BridgePaths {
        state_root: args.state_root.clone(),
    };
    let dir = paths.dir(&args.bridge);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("lem-bridge: cannot create state dir {}: {e}", dir.display());
        return EXIT_FATAL;
    }
    let _lock = match acquire_single_instance_lock(&dir) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            eprintln!(
                "lem-bridge: bridge {} is already supervised (supervisor.lock held)",
                args.bridge
            );
            return EXIT_PRECONDITION;
        }
        Err(e) => {
            eprintln!("lem-bridge: supervisor.lock: {e}");
            return EXIT_FATAL;
        }
    };
    // T4 W5: refuse symlinked state files BEFORE any write (the one-shot door writes
    // rendered.argv.json / status.json / the WAL through the shared machinery).
    if let Err(e) = refuse_symlinked_state_files(&dir) {
        eprintln!("lem-bridge: {e}");
        return EXIT_FATAL;
    }
    let loaded = match paths.load_bundle(&args.bridge) {
        Ok(Some(pb)) => pb,
        Ok(None) => {
            eprintln!(
                "lem-bridge: no persisted bundle for bridge {} — push one first (§4.4)",
                args.bridge
            );
            return EXIT_PRECONDITION;
        }
        Err(e) => {
            eprintln!("lem-bridge: bundle load failed: {e}");
            return EXIT_FATAL;
        }
    };
    // one-shot: collapse existence once, exactly like the CLI's `bridge run`
    let secrets = args.secrets_dir.as_deref().filter(|p| p.exists());
    match crate::run_bridge(&loaded.bundle, &paths, secrets) {
        Ok(outcome) => {
            let line = serde_json::to_string(&serde_json::json!({
                "run_id": outcome.run_id,
                "records": outcome.records,
                "exit_code": outcome.exit_code,
                "crash_class": outcome.crash_class,
                "bundle_sha256": loaded.bundle.content_sha256(),
                "bundle_degraded": loaded.degraded,
            }))
            .unwrap_or_default();
            let mut out = std::io::stdout().lock();
            match writeln!(out, "{line}") {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(e) => {
                    eprintln!("lem-bridge: stdout: {e}");
                    return EXIT_FATAL;
                }
            }
            if outcome.exit_code == Some(0) {
                EXIT_OK
            } else {
                EXIT_FATAL
            }
        }
        Err(e) => {
            // run_bridge maps outcomes onto its error strings; for missing secrets it has
            // ALREADY written the waiting_for_secret status.json (unified missing shape).
            let msg = e.to_string();
            eprintln!("lem-bridge: {msg}");
            if msg.starts_with("missing_secret") {
                EXIT_PRECONDITION
            } else if msg.contains("failed validation at boot") {
                EXIT_USAGE
            } else {
                EXIT_FATAL
            }
        }
    }
}

/// The supervised lifecycle (§4.2). Returns the process exit code.
fn supervise(args: &RunArgs) -> i32 {
    let paths = BridgePaths {
        state_root: args.state_root.clone(),
    };
    let dir = paths.dir(&args.bridge);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("lem-bridge: cannot create state dir {}: {e}", dir.display());
        return EXIT_FATAL;
    }

    // ---- single instance (§4.2): one supervisor per bridge, ever ----
    let _lock = match acquire_single_instance_lock(&dir) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            eprintln!(
                "lem-bridge: supervisor for bridge {} is already running (supervisor.lock held)",
                args.bridge
            );
            return EXIT_PRECONDITION;
        }
        Err(e) => {
            eprintln!("lem-bridge: supervisor.lock: {e}");
            return EXIT_FATAL;
        }
    };
    // T4 W5: refuse symlinked state files BEFORE PidFileGuard writes supervisor.pid.
    if let Err(e) = refuse_symlinked_state_files(&dir) {
        eprintln!("lem-bridge: {e}");
        return EXIT_FATAL;
    }
    let _pid_file = match PidFileGuard::create(&dir) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("lem-bridge: supervisor.pid: {e}");
            return EXIT_FATAL;
        }
    };
    // T4 review: a failed disposition install is a FATAL setup error — never run a supervisor
    // that cannot answer TERM. (The pid-file guard drops → supervisor.pid removed on return.)
    if let Err(e) = install_stop_handlers() {
        eprintln!("lem-bridge: cannot install SIGTERM/SIGINT handlers: {e}");
        return EXIT_FATAL;
    }

    // ---- boot: load the persisted bundle (§4.4 boot policy — never the store) ----
    let loaded = match paths.load_bundle(&args.bridge) {
        Ok(Some(pb)) => pb,
        Ok(None) => {
            eprintln!(
                "lem-bridge: no persisted bundle for bridge {} — push one first (§4.4)",
                args.bridge
            );
            return EXIT_PRECONDITION;
        }
        Err(e) => {
            eprintln!("lem-bridge: bundle load failed: {e}");
            return EXIT_FATAL;
        }
    };
    let bundle = loaded.bundle;
    let status = StatusWriter {
        dir: &dir,
        bridge: &args.bridge,
        bundle_sha256: bundle.content_sha256(),
        degraded: loaded.degraded,
    };

    // ---- §4.4 validate-before-apply boot gate (review B1): a persisted bundle is validated
    // BEFORE any spawn or state write — a hand-edited or corrupt-but-parseable cache is
    // refused, never executed (same gate run_bridge applies). ----
    if let Err(reports) = validate_bundle(&bundle, PolicyLimits::default()) {
        eprintln!(
            "lem-bridge: bundle failed validation at boot (§4.4 validate-before-apply): {}",
            join_reports(&reports)
        );
        return EXIT_USAGE;
    }

    // ---- adoption (§4.2 pid_match): re-adopt an engine this bridge did not start. The
    // check runs BEFORE any status write: a mismatch refusal leaves no state behind. ----
    let mut consecutive_quick: u32 = 0;
    let mut generation: u64 = 0;
    match adoption_check(&dir, &bundle) {
        Adoption::Fresh => {}
        Adoption::Mismatch => {
            eprintln!(
                "lem-bridge: engine.pid names a LIVE process whose cmdline contradicts pid_match \
                 — refusing to spawn a duplicate (precondition; the process was left alive)"
            );
            return EXIT_PRECONDITION;
        }
        Adoption::Adopted(pid) => {
            generation += 1;
            // T4 review: the detail distinguishes the two adoption evidence classes —
            // `pid_match` VERIFIED the identity; without it the bridge's own pid record
            // IS the evidence (weaker, and worth saying so in the status document).
            let via = if bundle.launch.pid_match.is_some() {
                format!("adopted live engine {pid} via engine.pid + pid_match")
            } else {
                format!("adopted live engine {pid} via engine.pid (no pid_match)")
            };
            status.write(
                BridgeState::Ready,
                Some(pid),
                None,
                generation,
                serde_json::json!({"detail": via}),
            );
            match monitor_adopted(
                pid,
                Duration::from_secs_f64(bundle.policy.drain_timeout_s),
                &status,
                generation,
            ) {
                AdoptedEnd::Drained => {
                    let _ = std::fs::remove_file(dir.join("engine.pid"));
                    status.write(
                        BridgeState::Stopped,
                        None,
                        None,
                        generation,
                        serde_json::json!({"detail": "adopted engine drained"}),
                    );
                    return EXIT_OK;
                }
                AdoptedEnd::Exited => {
                    let _ = std::fs::remove_file(dir.join("engine.pid"));
                    // T4 review: a VISIBLE transition before the backoff breath — the
                    // operator must not sit on a stale `ready` document while the
                    // supervisor waits to take over.
                    status.write(
                        BridgeState::Starting,
                        None,
                        None,
                        generation,
                        serde_json::json!({"detail": format!(
                            "adopted engine exited — restart in {:.2}s",
                            bundle.policy.restart_backoff.initial_s
                        )}),
                    );
                    // The adopted engine is gone — take over with supervised sessions after
                    // the initial backoff breath (same restart discipline as a crash).
                    if stop_aware_sleep(Duration::from_secs_f64(
                        bundle.policy.restart_backoff.initial_s,
                    )) {
                        status.write(
                            BridgeState::Stopped,
                            None,
                            None,
                            generation,
                            serde_json::json!({"detail": "stopped after adopted engine exited"}),
                        );
                        return EXIT_OK;
                    }
                }
            }
        }
    }
    status.write(
        BridgeState::Starting,
        None,
        None,
        generation,
        serde_json::json!({}),
    );

    // ---- session loop: prepare → spawn/ingest → classify → backoff ----
    let drain_timeout = Duration::from_secs_f64(bundle.policy.drain_timeout_s);
    loop {
        if stop_requested() {
            status.write(
                BridgeState::Stopped,
                None,
                None,
                generation,
                serde_json::json!({"detail": "stopped before first session"}),
            );
            return EXIT_OK;
        }

        // Prepare ONE session (shared with the one-shot path — no forks). The secrets dir
        // is re-checked per attempt: a secret dropped in AFTER boot must end the wait (§4.4
        // waiting_for_secret is a WAIT state — the operator plants the file whenever ready).
        let secrets = args.secrets_dir.as_deref().filter(|p| p.exists());
        let prepared = match prepare_session(&bundle, &paths, secrets) {
            Ok(p) => p,
            Err(PrepareError::MissingSecrets { missing }) => {
                // §4.4: waiting_for_secret is a WAIT, never a crash loop — unified prefixed
                // missing shape, retry at min(heartbeat_s, 2 s), stop-aware.
                status.write(
                    BridgeState::WaitingForSecret,
                    None,
                    None,
                    generation,
                    serde_json::json!({"missing": missing}),
                );
                let retry = bundle.policy.heartbeat_s.min(2.0).max(0.05);
                if stop_aware_sleep(Duration::from_secs_f64(retry)) {
                    status.write(
                        BridgeState::Stopped,
                        None,
                        None,
                        generation,
                        serde_json::json!({"detail": "stopped while waiting_for_secret"}),
                    );
                    return EXIT_OK;
                }
                continue;
            }
            Err(PrepareError::Failed(e)) => {
                // Any other render/resolve refusal is fatal — never a wait (§4.4). The
                // StatusWriter already exists at this point: leave a TERMINAL stopped status
                // instead of a stale starting/ready document (T4 W3). No engine was spawned
                // (pid null) and no run id was minted (prepare never completed).
                fatal_status(
                    &status,
                    0,
                    None,
                    generation,
                    &format!("session prepare failed (fatal — not a wait state): {e}"),
                );
                eprintln!("lem-bridge: session prepare failed (fatal — not a wait state): {e}");
                return EXIT_FATAL;
            }
        };

        generation += 1;
        let run_id = prepared.run_id.clone();
        status.write(
            BridgeState::Starting,
            None,
            Some(&run_id),
            generation,
            serde_json::json!({}),
        );

        // Spawn + ingest through the shared session machinery; engine.pid and the status
        // transitions ride the lifecycle events. The supervisor keeps no in-memory artifact
        // copy: the WAL file is the durable record (§4.2).
        let last_pid = Cell::new(0u32);
        let mut on_event = |ev: SessionEvent| {
            match ev {
                SessionEvent::Spawned(pid) => {
                    last_pid.set(pid);
                    // T4 W5: O_NOFOLLOW — a planted symlink at engine.pid is refused, never
                    // written through (the boot gate already refused the pre-existing case).
                    if let Err(e) = crate::fsutil::safe_write(
                        &dir.join("engine.pid"),
                        format!("{pid}\n").as_bytes(),
                        0o600,
                    ) {
                        eprintln!("lem-bridge: engine.pid write failed: {e}");
                    }
                    status.write(
                        BridgeState::Ready,
                        Some(pid),
                        Some(&run_id),
                        generation,
                        serde_json::json!({}),
                    );
                }
                SessionEvent::Draining => {
                    status.write(
                        BridgeState::Draining,
                        Some(last_pid.get()),
                        Some(&run_id),
                        generation,
                        serde_json::json!({}),
                    );
                }
            }
        };
        let outcome = run_session(SessionRequest {
            bundle: &bundle,
            paths: &paths,
            prepared: &prepared,
            stop: Some(&STOP),
            drain_timeout,
            on_event: Some(&mut on_event),
            collect_artifact: false,
        });
        // Reap: the session ended — the engine is gone or about to be; clear the record so
        // the next boot never adopts a stale pid.
        let _ = std::fs::remove_file(dir.join("engine.pid"));

        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => {
                // T4 review (tester candidate #2): never leave `ready`/running standing
                // after a fatal session failure — terminal status first, observability
                // must reflect reality even on the error path. Shared helper with the
                // prepare-refusal arm so the two cannot drift (T4 W3); `run_id` is in
                // scope here, so the terminal document carries it.
                fatal_status(
                    &status,
                    last_pid.get(),
                    Some(&run_id),
                    generation,
                    &format!("session fatal: {e}"),
                );
                eprintln!("lem-bridge: session failed (fatal): {e}");
                return EXIT_FATAL;
            }
        };
        // engine.pid bookkeeping cross-check: the Spawned event wrote the record at spawn
        // time and the session outcome carries the same pid (0 = aborted before spawn). A
        // mismatch would mean a duplicated or missed event — and engine.pid is what the
        // NEXT boot adopts, so it is worth a loud line rather than silence.
        if outcome.pid != 0 && outcome.pid != last_pid.get() {
            eprintln!(
                "lem-bridge: engine pid mismatch (event {}, outcome {}) — engine.pid record may not reflect the reaped engine",
                last_pid.get(),
                outcome.pid
            );
        }

        if outcome.stop_observed {
            // §4.2 drain ran: TERM forwarded (run_session), engine exited — or KILL after
            // drain_timeout. Either way this is a clean stop, not a crash.
            let detail = if outcome.killed {
                format!(
                    "drain timeout — SIGKILL after {:.1}s",
                    bundle.policy.drain_timeout_s
                )
            } else {
                "drain complete — engine exited after SIGTERM".to_string()
            };
            status.write(
                BridgeState::Stopped,
                None,
                Some(&outcome.run_id),
                generation,
                serde_json::json!({"detail": detail}),
            );
            return EXIT_OK;
        }

        // ---- crash classification (§4.2): EVERY sub-CRASH_QUICK_S exit counts (clean status
        // included — a supervised engine that exits instantly is a crash loop whatever the
        // code says); only long-running exits reset the counter ----
        let survived = outcome.survived.as_secs_f64();
        let quick = survived < CRASH_QUICK_S;
        if quick {
            consecutive_quick = consecutive_quick.saturating_add(1);
        } else {
            consecutive_quick = 0;
        }

        let rb = &bundle.policy.restart_backoff;
        if quick && consecutive_quick >= rb.crash_loop_limit {
            status.write(
                BridgeState::CrashLoop,
                None,
                Some(&outcome.run_id),
                generation,
                serde_json::json!({"detail": format!(
                    "crash-loop parked: {consecutive_quick} consecutive quick crashes \
                     (< {CRASH_QUICK_S}s) reached crash_loop_limit {}",
                    rb.crash_loop_limit
                )}),
            );
            eprintln!(
                "lem-bridge: crash-loop limit reached ({consecutive_quick} quick crashes) — \
                 parked in state crash_loop"
            );
            return EXIT_FATAL;
        }

        // Restart backoff: initial_s * factor^(n-1), capped at max_s (n = consecutive quick
        // crashes; 0 → initial). Stop-aware: a drain request during the breath exits cleanly.
        let n = consecutive_quick.max(1) as f64;
        let delay = (rb.initial_s * rb.factor.powf(n - 1.0)).min(rb.max_s);
        status.write(
            BridgeState::Starting,
            None,
            Some(&outcome.run_id),
            generation,
            serde_json::json!({"detail": format!(
                "engine ended ({}, survived {:.1}s){}; restart #{} in {:.2}s",
                outcome.crash_class,
                survived,
                if quick {
                    format!(", quick crash {consecutive_quick}/{}", rb.crash_loop_limit)
                } else {
                    String::new()
                },
                consecutive_quick + 1,
                delay
            )}),
        );
        if stop_aware_sleep(Duration::from_secs_f64(delay)) {
            status.write(
                BridgeState::Stopped,
                None,
                Some(&outcome.run_id),
                generation,
                serde_json::json!({"detail": "stopped during restart backoff"}),
            );
            return EXIT_OK;
        }
    }
}

// ---------------------------------------------------------------- status / stop subcommands

/// `status`: print the bridge's status.json verbatim (wire state + identity block).
pub fn status(state_root: &Path, bridge: &str) -> i32 {
    // T4 review: the door validates the bridge name and routes through `BridgePaths::dir`
    // itself — not only the composition root — so no caller can bypass the §4.5 slug rules.
    if let Err(why) = lem_proto::validate_bridge_name(bridge) {
        eprintln!("lem-bridge: bad bridge name {bridge}: {why}");
        return EXIT_USAGE;
    }
    let paths = BridgePaths {
        state_root: state_root.to_path_buf(),
    };
    let path = paths.dir(bridge).join("status.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut out = std::io::stdout().lock();
            match out.write_all(&bytes).and_then(|()| out.flush()) {
                Ok(()) => EXIT_OK,
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => EXIT_OK,
                Err(e) => {
                    eprintln!("lem-bridge: stdout: {e}");
                    EXIT_FATAL
                }
            }
        }
        Err(_) => {
            eprintln!("lem-bridge: no status.json for bridge {bridge} yet (never supervised?)");
            EXIT_PRECONDITION
        }
    }
}

/// `stop`: SIGTERM the running supervisor (its `supervisor.pid`), starting the §4.2 drain.
/// Fire-and-forget: the drill/operator waits for the supervisor's own exit.
pub fn stop(state_root: &Path, bridge: &str) -> i32 {
    // T4 review: same door hygiene as `status` — name validation + `BridgePaths::dir`.
    if let Err(why) = lem_proto::validate_bridge_name(bridge) {
        eprintln!("lem-bridge: bad bridge name {bridge}: {why}");
        return EXIT_USAGE;
    }
    let paths = BridgePaths {
        state_root: state_root.to_path_buf(),
    };
    let dir = paths.dir(bridge);
    let pid_path = dir.join("supervisor.pid");
    let Some(pid) = read_pid_file(&pid_path) else {
        eprintln!("lem-bridge: no supervisor.pid for bridge {bridge} — not running");
        return EXIT_PRECONDITION;
    };
    if !pid_alive(pid) {
        eprintln!("lem-bridge: supervisor pid {pid} for bridge {bridge} is not running");
        return EXIT_PRECONDITION;
    }
    send_signal(pid, rustix::process::Signal::TERM);
    let line = serde_json::json!({"stopping": pid, "bridge": bridge}).to_string();
    let mut out = std::io::stdout().lock();
    match writeln!(out, "{line}") {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(e) => {
            eprintln!("lem-bridge: stdout: {e}");
            return EXIT_FATAL;
        }
    }
    EXIT_OK
}