//! T4b supervisor drills S1–S7 — driven END-TO-END through the real `lem-bridge` binary
//! (`env!("CARGO_BIN_EXE_lem-bridge")`), never in-process: the binary is the production
//! surface, and the drills assert what an operator sees (exit codes, status.json,
//! engine.pid, WAL). Deterministic: every wait is a bounded poll (20 ms cadence, ≤10 s
//! deadline), every engine is a bounded `/bin/sh` script (≤8 s self-cap, TERM-aware), every
//! spawned process is reaped/killed by a RAII guard. No engine names anywhere (§11 purity):
//! drill-local identities only.
//!
//! S1 double-supervisor · S2 backoff + crash-loop · S3 drain TERM · S4 waiting→satisfied ·
//! S5 adopt happy · S6 adopt mismatch (exit 3, proc stays alive) · S7 invalid persisted
//! bundle refused at the boot gate · S8 clean-instant exit storm parks · S9 WAL-open
//! failure is fatal and orphans no engine · S10 SIGKILL releases the lock + stale
//! engine.pid removal · crash-classification boundary pins (T4 hardening wave) ·
//! T4 review wave: daemon-inherited-pipe drain bound (CRITICAL-1), prepare-fatal
//! terminal status (W3), symlinked state-site refusal (W5).

use lem_bridge::{run_bridge, BridgePaths};
use lem_proto::{
    ApplyPolicy, BridgeState, Bundle, LaunchTemplate, ModelRef, Policy, RecordKind, RestartBackoff,
};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_lem-bridge");

// ---------------------------------------------------------------- helpers

/// RAII temp state root: removed even when a drill panics mid-way.
struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("lem-sup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// RAII guard for every process a drill spawns: SIGKILL + reap on drop, so a failed
/// assertion never leaves an orphan or a zombie behind. Healthy drills stop the supervisor
/// gracefully via `stop`; this is the safety net (engines are bounded scripts and die on
/// their own within ≤8 s even if orphaned).
struct ChildGuard {
    child: Option<Child>,
    reaped: Option<ExitStatus>,
}
impl ChildGuard {
    fn new(child: Child) -> Self {
        ChildGuard {
            child: Some(child),
            reaped: None,
        }
    }
    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child already consumed").id()
    }
    /// Liveness probe: reaps + CACHES the exit status once the child exits (so later
    /// `wait` calls never race an already-reaped child).
    fn try_wait(&mut self) -> Option<ExitStatus> {
        if let Some(st) = &self.reaped {
            return Some(st.clone());
        }
        if let Some(c) = self.child.as_mut() {
            if let Ok(Some(st)) = c.try_wait() {
                self.reaped = Some(st.clone());
                return Some(st);
            }
        }
        None
    }
    /// Block (bounded) until the child exits; returns its status.
    fn wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(st) = self.try_wait() {
                return Some(st);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Graceful SIGTERM (drill-driven, e.g. ending an adopted foreign engine).
    fn term(&mut self) {
        if let Some(c) = self.child.as_ref() {
            if let Some(p) = rustix::process::Pid::from_raw(c.id() as i32) {
                let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
            }
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Bounded poll: `f` every 20 ms until true or the deadline passes. No fixed sleeps.
fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Drill bundle: literal launch templates (no `{{ }}` expressions), minimal schema/desired —
/// the same shape the lib unit fixtures use (they pass the §4.4 boot gate). `policy` carries
/// the drill's timing; `pid_match` opts into adoption identity. The §6 WAL cap is the
/// default 64 MiB (rotation off in practice); `drill_bundle_cap` pins an explicit cap.
fn drill_bundle(
    bridge: &str,
    args: Vec<String>,
    heartbeat_s: f64,
    backoff: (f64, f64, f64, u32),
    drain_timeout_s: f64,
    pid_match: Option<&str>,
) -> Bundle {
    drill_bundle_cap(
        bridge,
        args,
        heartbeat_s,
        backoff,
        drain_timeout_s,
        pid_match,
        64 * 1024 * 1024,
    )
}

/// Like `drill_bundle`, but with an explicit `max_log_bytes` — rotation drills pin the
/// smallest cap a validated bundle can carry (1 MiB, `PolicyLimits::min_max_log_bytes`).
#[allow(clippy::too_many_arguments)]
fn drill_bundle_cap(
    bridge: &str,
    args: Vec<String>,
    heartbeat_s: f64,
    backoff: (f64, f64, f64, u32),
    drain_timeout_s: f64,
    pid_match: Option<&str>,
    max_log_bytes: u64,
) -> Bundle {
    let expected_args = args.clone();
    Bundle {
        bridge: bridge.into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "deadbeefdeadbeef".into(),
        launch: LaunchTemplate {
            exe: "/bin/sh".into(),
            args,
            cwd: "/".into(),
            env_file: None,
            user: None,
            ulimits: vec![],
            pid_match: pid_match.map(str::to_string),
        },
        schema: serde_json::json!({"args": [], "env": [], "request": []}),
        desired: serde_json::json!({"bridge": bridge, "env": {}}),
        extraction_spec: "[level.default]\nregex = 'x'\n".into(),
        model: ModelRef {
            name: "drill-model".into(),
            sha256: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
            path: None,
        },
        policy: Policy {
            start_delay_s: 0.0,
            heartbeat_s,
            max_line_bytes: 4096,
            max_log_bytes,
            drain_timeout_s,
            restart_backoff: RestartBackoff {
                initial_s: backoff.0,
                max_s: backoff.1,
                factor: backoff.2,
                crash_loop_limit: backoff.3,
            },
            apply: ApplyPolicy::OnRestart,
        },
        capabilities: serde_json::json!({}),
        actions_toml: None,
        probe_toml: None,
        expected_rendered: serde_json::json!({
            "exe": "/bin/sh",
            "args": expected_args,
            "cwd": "/",
            "env": {},
        }),
        grant: None,
    }
}

fn persist(state: &Path, b: &Bundle) {
    lem_bridge::bundle_store::persist_bundle(state, b).unwrap();
}

fn state_str(state: &Path) -> String {
    state.display().to_string()
}

/// Spawn the supervisor in the background; stderr goes to a log file the drill can dump on
/// failure (assertion messages name it).
fn spawn_supervisor(state: &Path, bridge: &str, stderr_log: &Path) -> Child {
    let err = std::fs::File::create(stderr_log).unwrap();
    Command::new(BIN)
        .args(["run", "--state", &state_str(state), "--bridge", bridge])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err))
        .spawn()
        .unwrap()
}

/// Foreground run with a HARD deadline: a supervisor bug can never wedge the suite — after
/// `timeout` the child is killed and its (signal) status returned, so assertions fail
/// loudly instead of hanging. stderr is small by construction (the supervisor only prints
/// on failures), so the unclogged-pipe read-after-exit is safe.
fn run_supervisor(state: &Path, bridge: &str, timeout: Duration) -> (ExitStatus, String) {
    let mut child = Command::new(BIN)
        .args(["run", "--state", &state_str(state), "--bridge", bridge])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    break child.wait().expect("killed child must reap");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("supervisor wait failed: {e}"),
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    (status, stderr)
}

fn stop_supervisor(state: &Path, bridge: &str) -> Output {
    Command::new(BIN)
        .args(["stop", "--state", &state_str(state), "--bridge", bridge])
        .output()
        .unwrap()
}

fn read_status(state: &Path, bridge: &str) -> Option<serde_json::Value> {
    let bytes = std::fs::read(state.join("bridges").join(bridge).join("status.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_pid(state: &Path, bridge: &str) -> Option<u32> {
    std::fs::read_to_string(state.join("bridges").join(bridge).join("engine.pid"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// kill -0 liveness for processes the drill does not own (the supervisor's engine).
fn pid_alive(pid: u32) -> bool {
    rustix::process::Pid::from_raw(pid as i32)
        .map(|p| rustix::process::test_kill_process(p).is_ok())
        .unwrap_or(false)
}

/// /proc state letter for a pid: `None` = gone (reaped), `Some('Z')` = zombie
/// (logically dead, awaiting a reaper), `Some(c)` = alive in state `c`. Mirrors the
/// supervisor's own Z-aware `pid_alive` parsing (state = first token after the last `)`).
fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_pid_comm, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().next().and_then(|s| s.chars().next())
}

/// True when the pid is logically gone: /proc entry absent OR zombie (a zombie
/// answers kill -0 but is dead — the Z-check the supervisor's adoption uses).
fn proc_gone(pid: u32) -> bool {
    !matches!(proc_state(pid), Some(c) if c != 'Z')
}

/// Any /proc entry whose cmdline carries the marker (an orphaned engine would for
/// its whole bounded lifetime; a killed+reaped one never shows).
fn proc_cmdline_contains(marker: &str) -> bool {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if raw
                .split(|b| *b == 0)
                .any(|a| String::from_utf8_lossy(a).contains(marker))
            {
                return true;
            }
        }
    }
    false
}

/// `persist_bundle` pre-provisions the per-bridge `wal/` dir (bundle_store), so "no session
/// ran" means the dir holds no run files — not that the dir is absent.
fn wal_dir_is_empty(state: &Path, bridge: &str) -> bool {
    let dir = state.join("bridges").join(bridge).join("wal");
    match std::fs::read_dir(&dir) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => true,
    }
}

/// Count newline-terminated (COMPLETE) lines across every regular file in a wal
/// dir — the P2/T5 drills' "what physically hit the disk" oracle. A torn tail
/// (unterminated final segment) is NOT counted, by construction.
fn wal_complete_lines(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(e.path()) else {
            continue;
        };
        n += bytes.iter().filter(|b| **b == b'\n').count();
    }
    n
}

fn wal_raws(state: &Path, bridge: &str) -> Vec<String> {
    let dir = state.join("bridges").join(bridge).join("wal");
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut files: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    files.sort();
    for f in files {
        let Ok(txt) = std::fs::read_to_string(&f) else {
            continue;
        };
        for line in txt.lines() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(raw) = v["raw"].as_str() {
                    out.push(raw.to_string());
                }
            }
        }
    }
    out
}

fn stderr_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| format!("<no stderr log: {e}>"))
}

/// Bounded, TERM-aware engine script: trap-first (drain-friendly — `trap_action` is what the
/// engine does on the forwarded TERM, e.g. print its drain line), optional `body`, then a
/// loop capped at `iters` × 0.2 s (≤8 s) so an orphaned engine (drill panic) dies on its
/// own quickly. Multi-command shape: never exec-optimized, argv stays intact for
/// /proc-based pid_match checks. No engine names (§11): drill-local output only.
fn engine_script(trap_action: &str, body: &str, iters: u32) -> String {
    let body = if body.trim().is_empty() {
        String::new()
    } else {
        format!("{body}; ")
    };
    format!(
        "trap '{trap_action}' TERM INT; {body}i=0; while [ $i -lt {iters} ]; do sleep 0.2; i=$((i+1)); done"
    )
}

fn sh_args(script: &str) -> Vec<String> {
    vec!["-c".into(), script.into()]
}

/// Wait for the supervisor to reach `ready` with an engine pid recorded; returns the pid.
fn wait_ready(state: &Path, bridge: &str, timeout: Duration) -> Option<u32> {
    wait_until(timeout, || {
        matches!(&read_status(state, bridge), Some(s) if s["state"] == serde_json::json!("ready"))
            && read_pid(state, bridge).is_some()
    })
    .then(|| read_pid(state, bridge).unwrap())
}

// ---------------------------------------------------------------- S1 double-supervisor

#[test]
fn s1_second_supervisor_is_refused_while_one_holds_the_lock() {
    let tmp = TempDir::new("s1");
    let state = tmp.path().join("state");
    let bridge = "sup-s1";
    let script = engine_script("exit 0", "echo s1-up", 40);
    let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let log = tmp.path().join("s1-sup-a.stderr");
    let mut sup_a = ChildGuard::new(spawn_supervisor(&state, bridge, &log));

    // A comes up: ready + engine.pid recorded
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .expect("supervisor A never became ready");
    assert_eq!(read_pid(&state, bridge), Some(engine_pid));
    assert!(pid_alive(engine_pid), "engine A died right after spawn");

    // B refuses immediately: lock held → exit 3 (precondition), stderr says why
    let (b_status, b_err) = run_supervisor(&state, bridge, Duration::from_secs(10));
    assert_eq!(
        b_status.code(),
        Some(3),
        "second supervisor must refuse with precondition 3; stderr: {b_err}"
    );
    assert!(
        b_err.contains("already running"),
        "B stderr must explain the lock: {b_err}"
    );

    // A is untouched and still supervising
    assert!(sup_a.try_wait().is_none(), "supervisor A died while B was refused");
    assert!(
        pid_alive(engine_pid),
        "engine A died during the double-supervisor drill"
    );
    assert_eq!(read_pid(&state, bridge), Some(engine_pid));

    // `stop` → A drains its engine and exits 0; everything is reaped
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop subcommand failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let exit = sup_a
        .wait(Duration::from_secs(10))
        .expect("supervisor A did not exit after stop");
    assert_eq!(
        exit.code(),
        Some(0),
        "clean drain stop must exit 0; stderr: {}",
        stderr_text(&log)
    );

    let st = read_status(&state, bridge).expect("status.json after stop");
    assert_eq!(st["state"], serde_json::json!("stopped"), "{st}");
    assert!(
        !state.join("bridges").join(bridge).join("engine.pid").exists(),
        "engine.pid must be reaped"
    );
    assert!(
        !state.join("bridges").join(bridge).join("supervisor.pid").exists(),
        "supervisor.pid must be removed on clean exit"
    );
    assert!(!pid_alive(engine_pid), "engine A must be gone after the drain");
}

// ---------------------------------------------------------------- S2 backoff + crash-loop

#[test]
fn s2_backoff_grows_and_the_crash_loop_parks_at_the_limit() {
    let tmp = TempDir::new("s2");
    let state = tmp.path().join("state");
    let bridge = "sup-s2";
    // quick-crashing engine: exit 7 immediately → survived < CRASH_QUICK_S → quick crash
    let b = drill_bundle(bridge, sh_args("exit 7"), 0.25, (0.05, 0.2, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let t0 = Instant::now();
    let (status, stderr) = run_supervisor(&state, bridge, Duration::from_secs(10));
    let elapsed = t0.elapsed();

    assert_eq!(
        status.code(),
        Some(1),
        "crash-loop park is a fatal stop (1); stderr: {stderr}"
    );

    let st = read_status(&state, bridge).expect("status.json after park");
    assert_eq!(st["state"], serde_json::json!("crash_loop"), "{st}");
    assert_eq!(
        st["generation"],
        serde_json::json!(3),
        "exactly crash_loop_limit sessions must have run: {st}"
    );
    let detail = st["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("crash_loop_limit") && detail.contains('3'),
        "park detail must name the limit: {detail}"
    );

    // one WAL file per session run_id — exactly 3 sessions happened (no 4th after parking)
    let wal_dir = state.join("bridges").join(bridge).join("wal");
    let sessions = std::fs::read_dir(&wal_dir)
        .unwrap_or_else(|e| panic!("wal dir missing: {e}"))
        .count();
    assert_eq!(sessions, 3, "expected exactly 3 session WAL files, got {sessions}");

    // backoff actually waited: initial 0.05 + 0.05·2 = 0.15 s of sleeps minimum (plus spawn
    // overhead), and bounded well under a runaway (the engine exits in ms; nothing else can
    // stretch this)
    assert!(
        elapsed >= Duration::from_millis(150),
        "backoff sleeps missing: elapsed {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(8), "runaway restart loop: {elapsed:?}");

    // no stale engine.pid after parking
    assert!(!state.join("bridges").join(bridge).join("engine.pid").exists());
}

// ---------------------------------------------------------------- S3 drain TERM

#[test]
fn s3_sigterm_drains_the_engine_with_a_forwarded_term_not_a_kill() {
    let tmp = TempDir::new("s3");
    let state = tmp.path().join("state");
    let bridge = "sup-s3";
    // engine traps TERM: on the forwarded signal it prints its drain line and exits 0
    let script = engine_script("echo drained-by-term; exit 0", "echo s3-up", 40);
    let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let log = tmp.path().join("s3-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log)));

    // `stop` → SIGTERM to the supervisor → §4.2 drain: TERM forwarded to the engine
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let exit = sup
        .wait(Duration::from_secs(10))
        .expect("supervisor did not exit after stop");
    assert_eq!(
        exit.code(),
        Some(0),
        "clean drain exit 0; stderr: {}",
        stderr_text(&log)
    );

    let st = read_status(&state, bridge).expect("status.json after drain");
    assert_eq!(st["state"], serde_json::json!("stopped"), "{st}");
    let detail = st["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("drain complete"),
        "drain must complete without a kill: {detail}"
    );

    // the engine TRAPped the forwarded TERM (graceful drain, not SIGKILL): its trap line
    // reached the WAL next to its up line
    let raws = wal_raws(&state, bridge);
    assert!(raws.iter().any(|r| r == "s3-up"), "engine-up line missing: {raws:?}");
    assert!(
        raws.iter().any(|r| r == "drained-by-term"),
        "forwarded-TERM drain line missing from WAL: {raws:?}"
    );

    // bookkeeping reaped
    assert!(!state.join("bridges").join(bridge).join("engine.pid").exists());
    assert!(!state.join("bridges").join(bridge).join("supervisor.pid").exists());
    assert!(!pid_alive(engine_pid), "engine must be gone after the drain");
}

// ---------------------------------------------------------------- S4 waiting → satisfied

#[test]
fn s4_waiting_for_secret_is_a_stable_wait_then_recovers_when_planted() {
    let tmp = TempDir::new("s4");
    let state = tmp.path().join("state");
    let bridge = "sup-s4";
    let script = engine_script("exit 0", "echo s4-up", 40);
    let mut b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    // §4.4: desired.env ⊆ schema.env — declare the ref on both sides
    b.schema["env"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"name": "API_KEY", "type": "string"}));
    b.desired["env"]
        .as_object_mut()
        .unwrap()
        .insert("API_KEY".into(), serde_json::json!("secret:s4_key"));
    persist(&state, &b);

    let log = tmp.path().join("s4-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));

    // phase 1: waiting_for_secret with the unified missing shape — and STABLE (a wait, never
    // a crash loop): no engine, no WAL, generation stays 0 across several retry cycles
    let st = wait_until(Duration::from_secs(10), || {
        matches!(&read_status(&state, bridge), Some(s) if s["state"] == serde_json::json!("waiting_for_secret"))
    })
    .then(|| read_status(&state, bridge).unwrap())
    .unwrap_or_else(|| panic!("never reached waiting_for_secret; stderr: {}", stderr_text(&log)));
    assert_eq!(
        st["missing"],
        serde_json::json!(["secret:s4_key"]),
        "unified prefixed missing shape: {st}"
    );
    assert_eq!(st["generation"], serde_json::json!(0), "{st}");
    assert!(
        !state.join("bridges").join(bridge).join("engine.pid").exists(),
        "no engine while waiting"
    );
    assert!(wal_dir_is_empty(&state, bridge), "no session WAL while waiting");

    std::thread::sleep(Duration::from_millis(1600)); // ≈3+ retry cycles at min(heartbeat,2s)=0.25s
    let st2 = read_status(&state, bridge).unwrap();
    assert_eq!(
        st2["state"],
        serde_json::json!("waiting_for_secret"),
        "the wait must be stable, not a crash loop: {st2}"
    );
    assert_eq!(st2["generation"], serde_json::json!(0), "{st2}");

    // phase 2: plant the secret (0400 — §4.4 mode gate) → the retry loop resolves it
    let secrets = state.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let key = secrets.join("s4_key");
    std::fs::write(&key, "lem-s4-secret-value").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o400)).unwrap();

    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("never recovered after the secret appeared; stderr: {}", stderr_text(&log)));
    assert_eq!(read_pid(&state, bridge), Some(engine_pid));
    assert!(pid_alive(engine_pid), "recovered engine died right after spawn");
    // the WAL file is opened moments after the Spawned event — poll for it, don't race it
    assert!(
        wait_until(Duration::from_secs(5), || !wal_dir_is_empty(&state, bridge)),
        "recovered session must write a WAL"
    );
    let st3 = read_status(&state, bridge).unwrap();
    assert_eq!(st3["state"], serde_json::json!("ready"), "{st3}");
    // T4 test review: status frame VALUE pin — the identity hash must be the bundle's own
    // content_sha256, not merely a present key (drift/identity contract consumed by servers).
    assert_eq!(
        st3["bundle_sha256"],
        serde_json::json!(b.content_sha256()),
        "status must carry the exact bundle content hash: {st3}"
    );
    assert_eq!(st3["generation"], serde_json::json!(1), "first session only: {st3}");

    // clean stop
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(stop_out.status.code(), Some(0));
    let exit = sup
        .wait(Duration::from_secs(10))
        .expect("supervisor did not exit after stop");
    assert_eq!(exit.code(), Some(0), "stderr: {}", stderr_text(&log));
    let st4 = read_status(&state, bridge).unwrap();
    assert_eq!(st4["state"], serde_json::json!("stopped"), "{st4}");
    assert!(!pid_alive(engine_pid), "engine must be gone after the drain");
}

// ---------------------------------------------------------------- S5 adopt happy

#[test]
fn s5_adopts_a_live_engine_then_takes_over_and_drains() {
    let tmp = TempDir::new("s5");
    let state = tmp.path().join("state");
    let bridge = "sup-s5";
    let marker = tmp.path().join("s5-spawned.marker");
    // the bundle's OWN engine drops the marker on spawn — adoption must NOT spawn it
    let script = engine_script("exit 0", &format!("echo s5-spawned > {}", marker.display()), 40);
    let b = drill_bundle(
        bridge,
        sh_args(&script),
        0.25,
        (0.1, 1.0, 2.0, 3),
        2.0,
        Some("lem-drill-adopt-token"),
    );
    persist(&state, &b);

    // a FOREIGN live engine whose cmdline carries the pid_match token (the token rides as
    // $0 of the -c script, so it stays in /proc/<pid>/cmdline). Bounded ≤8 s; the drill
    // TERMs it explicitly after the adoption assertions.
    let foreign_script = engine_script("exit 0", "", 40);
    let mut foreign = ChildGuard::new(
        Command::new("/bin/sh")
            .args(["-c", &foreign_script, "lem-drill-adopt-token"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let foreign_pid = foreign.pid();
    std::fs::write(
        state.join("bridges").join(bridge).join("engine.pid"),
        format!("{foreign_pid}\n"),
    )
    .unwrap();

    let log = tmp.path().join("s5-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));

    // adoption: ready with the FOREIGN pid; the bundle engine was NOT spawned (no marker)
    let st = wait_until(Duration::from_secs(10), || {
        matches!(&read_status(&state, bridge), Some(s)
            if s["state"] == serde_json::json!("ready") && s["pid"] == serde_json::json!(foreign_pid))
    })
    .then(|| read_status(&state, bridge).unwrap())
    .unwrap_or_else(|| panic!("never adopted the foreign engine; stderr: {}", stderr_text(&log)));
    let detail = st["detail"].as_str().unwrap_or("");
    assert!(detail.contains("adopted"), "adoption detail missing: {detail}");
    assert!(!marker.exists(), "supervisor spawned a duplicate engine instead of adopting");
    assert!(
        pid_alive(foreign_pid),
        "the foreign engine must still be alive during adoption"
    );
    assert_eq!(
        read_pid(&state, bridge),
        Some(foreign_pid),
        "engine.pid must keep the adopted pid"
    );

    // end the foreign engine (TERM + reap) → the supervisor takes over with a fresh session
    foreign.term();
    foreign
        .wait(Duration::from_secs(10))
        .expect("foreign engine did not exit after TERM");
    assert!(
        wait_until(Duration::from_secs(10), || marker.exists()),
        "supervisor never took over with a fresh session"
    );
    let new_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("takeover session never became ready; stderr: {}", stderr_text(&log)));
    assert_ne!(new_pid, foreign_pid, "takeover must be a NEW engine process");
    assert_eq!(read_pid(&state, bridge), Some(new_pid));
    assert!(pid_alive(new_pid), "takeover engine died right after spawn");

    // clean stop drains the taken-over engine
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(stop_out.status.code(), Some(0));
    let exit = sup
        .wait(Duration::from_secs(10))
        .expect("supervisor did not exit after stop");
    assert_eq!(exit.code(), Some(0), "stderr: {}", stderr_text(&log));
    let st = read_status(&state, bridge).unwrap();
    assert_eq!(st["state"], serde_json::json!("stopped"), "{st}");
    assert!(!state.join("bridges").join(bridge).join("engine.pid").exists());
    assert!(!pid_alive(new_pid), "takeover engine must be gone after the drain");
}

// ---------------------------------------------------------------- S6 adopt mismatch

#[test]
fn s6_adoption_mismatch_exits_3_and_leaves_the_process_alive() {
    let tmp = TempDir::new("s6");
    let state = tmp.path().join("state");
    let bridge = "sup-s6";
    let marker = tmp.path().join("s6-spawned.marker");
    let script = engine_script("exit 0", &format!("echo s6-spawned > {}", marker.display()), 40);
    let b = drill_bundle(
        bridge,
        sh_args(&script),
        0.25,
        (0.1, 1.0, 2.0, 3),
        2.0,
        Some("lem-drill-match-token"),
    );
    persist(&state, &b);

    // a FOREIGN live engine whose cmdline does NOT carry the pid_match token
    let foreign_script = engine_script("exit 0", "", 40);
    let mut foreign = ChildGuard::new(
        Command::new("/bin/sh")
            .args(["-c", &foreign_script, "lem-drill-OTHER-token"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let foreign_pid = foreign.pid();
    std::fs::write(
        state.join("bridges").join(bridge).join("engine.pid"),
        format!("{foreign_pid}\n"),
    )
    .unwrap();

    let (status, stderr) = run_supervisor(&state, bridge, Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(3),
        "mismatch must be a precondition refusal (3); stderr: {stderr}"
    );
    assert!(
        stderr.contains("pid_match"),
        "stderr must explain the refusal: {stderr}"
    );

    // the foreign process was LEFT ALIVE (precondition refusal, not a kill)
    assert!(
        foreign.try_wait().is_none(),
        "the mismatched process must be left alone"
    );
    assert!(pid_alive(foreign_pid));
    // nothing else was touched: no spawn, no session WAL, no status, engine.pid record intact
    assert!(!marker.exists(), "supervisor spawned despite the mismatch");
    assert!(wal_dir_is_empty(&state, bridge), "no session WAL after a mismatch refusal");
    assert!(
        !state.join("bridges").join(bridge).join("status.json").exists(),
        "a mismatch refusal must leave no status behind"
    );
    assert_eq!(
        read_pid(&state, bridge),
        Some(foreign_pid),
        "engine.pid record must be untouched"
    );

    // cleanup: the guard kills + reaps the foreign engine
}

// ---------------------------------------------------------------- S7 invalid persisted bundle

#[test]
fn s7_invalid_persisted_bundle_is_refused_at_the_boot_gate() {
    let tmp = TempDir::new("s7");
    let state = tmp.path().join("state");
    let bridge = "sup-s7";
    let marker = tmp.path().join("s7-spawned.marker");
    let script = engine_script("exit 0", &format!("echo s7-spawned > {}", marker.display()), 40);
    let mut b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    b.model.name = String::new(); // §4.4: model.name must be non-empty
    // RAW persist (persist_bundle does NOT validate — apply_bundle does): the envelope
    // self-hash is recomputed over the INVALID content, so the loader accepts it and only
    // the boot validation gate can refuse it.
    persist(&state, &b);
    // the persisted cache LOADS (sha-consistent) — proving the refusal comes from the gate
    let loaded = lem_bridge::bundle_store::load_bundle(&state, bridge)
        .unwrap()
        .expect("persisted bundle must load (sha-consistent)");
    assert_eq!(loaded.bundle.model.name, "");

    let (status, stderr) = run_supervisor(&state, bridge, Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(2),
        "bundle_invalid → 2 (§12.5); stderr: {stderr}"
    );
    assert!(stderr.contains("validation"), "stderr must name the gate: {stderr}");
    assert!(
        stderr.contains("model.name"),
        "stderr must name the offending field: {stderr}"
    );

    // refused BEFORE any spawn or state write
    assert!(!marker.exists(), "engine spawned despite the invalid bundle");
    assert!(wal_dir_is_empty(&state, bridge), "no session WAL after a boot-gate refusal");
    assert!(!state.join("bridges").join(bridge).join("engine.pid").exists());
    assert!(
        !state.join("bridges").join(bridge).join("status.json").exists(),
        "the boot gate must refuse before any state write"
    );
}

// ---------------------------------------------------------------- S9 WAL-open failure

/// T4 hardening (WAL-orphan, supervised door): a WAL that cannot be opened AFTER the
/// engine is up must end the supervisor FATAL (1) with the engine killed+reaped — the
/// spliced `?` used to ORPHAN the engine on IO failure. Sabotage: the WAL path is a
/// REGULAR FILE (deterministic, uid-independent; the per-run WAL FILE carries the
/// time-derived run_id and cannot be pre-created, so this directory-level equivalent
/// fails `create_dir_all` in the SAME match arm a `File::open` failure rides). The
/// Spawned event records the engine pid BEFORE the WAL open (engine.pid + status.json),
/// so the pid stays recoverable post-mortem via status.json even though the supervisor
/// dies within milliseconds of the spawn.
#[test]
fn s9_wal_open_failure_exits_fatal_and_orphans_no_engine() {
    let tmp = TempDir::new("s9");
    let state = tmp.path().join("state");
    let bridge = "sup-s9";
    let marker = format!("lem-s9-orphan-probe-{}", std::process::id());
    let script = engine_script("exit 0", &format!("echo s9-up {marker}"), 40);
    let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);
    // sabotage AFTER the load-time component guard (which would now refuse a wal-file at
    // boot): wal/ stays a REAL dir but becomes write-protected -> the POST-SPAWN
    // File::create of the session WAL fails (EACCES) -> kill+reap path under test.
    let wal = state.join("bridges").join(bridge).join("wal");
    std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o500)).unwrap();

    let log = tmp.path().join("s9-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    let exit = sup
        .wait(Duration::from_secs(10))
        .expect("supervisor did not exit after the WAL failure");
    assert_eq!(
        exit.code(),
        Some(1),
        "WAL failure is a fatal stop (1); stderr: {}",
        stderr_text(&log)
    );
    let err = stderr_text(&log);
    assert!(err.contains("open WAL"), "stderr must name the WAL failure: {err}");
    assert!(err.contains("session failed"), "{err}");

    // the Spawned event fired BEFORE the failure: status.json carries the engine pid.
    // T4 review (candidate #2 fixed): the fatal path now writes a TERMINAL stopped status
    // (detail "session fatal: ...") that still carries the pid for post-mortem.
    let st = read_status(&state, bridge).expect("status.json after the fatal session");
    assert_eq!(st["state"], serde_json::json!("stopped"), "fatal must leave a TERMINAL status, never ready/running: {st}");
    assert!(st["detail"].as_str().unwrap_or("").contains("session fatal"), "terminal detail must name the fatal: {st}");
    let engine_pid = st["pid"]
        .as_u64()
        .expect("the Spawned event must have recorded the engine pid")
        as u32;
    // engine.pid bookkeeping was cleaned up by the supervisor ...
    assert!(
        !state.join("bridges").join(bridge).join("engine.pid").exists(),
        "engine.pid must be reaped after the fatal session"
    );
    // ... and the engine is GONE: killed+reaped by the session machinery. Fail-closed:
    // alive at any sample = orphaned; still present (even Z) after 2 s = not reaped.
    // (The engine script self-caps at 8 s, so an orphan is unmistakably alive here.)
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match proc_state(engine_pid) {
            None => break, // fully reaped — the repair's kill+wait completed
            Some('Z') => {
                assert!(
                    Instant::now() < deadline,
                    "engine {engine_pid} not reaped (zombie for 2 s)"
                );
            }
            Some(_) => panic!("engine {engine_pid} was ORPHANED by the WAL failure — still alive"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // belt-and-suspenders: no live process carries the engine marker
    assert!(
        !proc_cmdline_contains(&marker),
        "engine marker still alive in /proc"
    );
}

// ---------------------------------------------------------------- S10 lock-on-kill

/// T4 hardening (lock-on-kill): a SIGKILLed supervisor must NOT keep holding
/// `supervisor.lock` — flock dies with the process (fd close at exit), so the next
/// supervisor acquires immediately and proceeds (never "already running"). Also pins
/// the stale-engine.pid path: a dead recorded pid is REMOVED (adoption Fresh → fresh
/// spawn), never adopted, never a precondition refusal. The stale supervisor.pid left
/// by the SIGKILL is overwritten by the successor.
#[test]
fn s10_sigkill_releases_the_lock_and_a_stale_engine_pid_is_removed() {
    let tmp = TempDir::new("s10");
    let state = tmp.path().join("state");
    let bridge = "sup-s10";
    let script = engine_script("exit 0", "echo s10-up", 40);
    let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let dir = state.join("bridges").join(bridge);
    let log_a = tmp.path().join("s10-a.stderr");
    let mut sup_a = ChildGuard::new(spawn_supervisor(&state, bridge, &log_a));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor A never became ready; stderr: {}", stderr_text(&log_a)));
    assert_eq!(read_pid(&state, bridge), Some(engine_pid));

    // SIGKILL (not TERM): no userspace cleanup runs — supervisor.pid AND engine.pid
    // are left behind as stale residue on disk.
    if let Some(p) = rustix::process::Pid::from_raw(sup_a.pid() as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
    }
    let a_exit = sup_a
        .wait(Duration::from_secs(5))
        .expect("A did not exit after SIGKILL");
    assert_eq!(a_exit.signal(), Some(9), "A must have died by SIGKILL: {a_exit:?}");
    assert!(
        dir.join("supervisor.pid").exists(),
        "SIGKILL leaves supervisor.pid behind (stale)"
    );
    assert_eq!(
        read_pid(&state, bridge),
        Some(engine_pid),
        "SIGKILL leaves engine.pid behind (stale)"
    );

    // end the orphaned engine (A's death does not signal it) so engine.pid is a STALE
    // record (dead pid) — the successor's adoption path must remove it, not adopt it.
    if let Some(p) = rustix::process::Pid::from_raw(engine_pid as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
    }
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(engine_pid)),
        "the orphaned engine did not die"
    );
    assert_eq!(
        read_pid(&state, bridge),
        Some(engine_pid),
        "the stale engine.pid must still be on disk before B boots"
    );

    // B starts immediately: the lock MUST be acquirable (A is dead — the flock died
    // with it), and the dead engine.pid must take the stale-removal path.
    let log_b = tmp.path().join("s10-b.stderr");
    let mut sup_b = ChildGuard::new(spawn_supervisor(&state, bridge, &log_b));
    // poll for a FRESH engine.pid (stale removed + new spawn) — NOT wait_ready: A's
    // stale status.json still says "ready" with the OLD pid, which would false-pass.
    let fresh = wait_until(Duration::from_secs(10), || {
        read_pid(&state, bridge).map(|p| p != engine_pid).unwrap_or(false)
    });
    assert!(
        fresh,
        "B never spawned a fresh engine — lock refusal or stale-adopt? stderr: {}",
        stderr_text(&log_b)
    );
    assert!(
        sup_b.try_wait().is_none(),
        "B exited early (must not refuse a dead supervisor's lock); stderr: {}",
        stderr_text(&log_b)
    );
    assert!(
        !stderr_text(&log_b).contains("already running"),
        "B must not see the lock as held: {}",
        stderr_text(&log_b)
    );
    let new_pid = read_pid(&state, bridge).unwrap();
    assert_ne!(new_pid, engine_pid);
    // supervisor.pid now names B (the stale A record was overwritten at B's boot)
    let sup_pid_file: u32 = std::fs::read_to_string(dir.join("supervisor.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(sup_pid_file, sup_b.pid());

    // clean stop of B (drill hygiene): drain → exit 0, bookkeeping reaped
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let b_exit = sup_b
        .wait(Duration::from_secs(10))
        .expect("B did not exit after stop");
    assert_eq!(b_exit.code(), Some(0), "stderr: {}", stderr_text(&log_b));
    let st = read_status(&state, bridge).expect("status.json after stop");
    assert_eq!(st["state"], serde_json::json!("stopped"), "{st}");
    assert!(!dir.join("engine.pid").exists());
    assert!(!dir.join("supervisor.pid").exists());
    assert!(!pid_alive(new_pid), "B's engine must be gone after the drain");
}

// ---------------------------------------------------------------- S11 status-shape cross-check

/// T4 hardening (status-shape cross-check): `waiting_for_secret` is written by TWO doors —
/// the one-shot `run_bridge` (state.rs `write_waiting_for_secret`: minimal {state, missing,
/// at}) and the supervisor's `StatusWriter` (full identity block + `missing`). The §4.4
/// contract both must honour: the SAME `BridgeState` wire name and the SAME unified prefixed
/// `missing` list (review E5). The document shapes differ BY DESIGN (state.rs: "The
/// supervisor has its own richer StatusWriter ... deliberately NOT touched here") — pinned
/// here so any future drift in EITHER direction is loud.
#[test]
fn s11_waiting_for_secret_status_shape_cross_check() {
    let tmp = TempDir::new("s11");
    let state = tmp.path().join("state");
    let bridge = "sup-s11";
    let script = engine_script("exit 0", "echo s11-up", 40);
    let mut b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    // two missing refs — secret + env_file — so the unified list shape is cross-checked,
    // not trivially one entry
    b.schema["env"].as_array_mut().unwrap().push(serde_json::json!({"name": "API_KEY", "type": "string"}));
    b.schema["env"].as_array_mut().unwrap().push(serde_json::json!({"name": "ENV_FILE_REF", "type": "string"}));
    b.desired["env"].as_object_mut().unwrap().insert("API_KEY".into(), serde_json::json!("secret:s11_key"));
    b.desired["env"].as_object_mut().unwrap().insert("ENV_FILE_REF".into(), serde_json::json!("env_file:s11_absent.env"));
    persist(&state, &b);

    // path 1: the one-shot door (in-process run_bridge — the CLI's `bridge run`)
    let paths = BridgePaths { state_root: state.clone() };
    let e = run_bridge(&b, &paths, None).unwrap_err().to_string();
    assert!(e.starts_with("missing_secret: "), "{e}");
    let status_path = state.join("bridges").join(bridge).join("status.json");
    let st_one: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();

    // path 2: the supervisor door (real binary) — same bundle, same missing refs. Remove
    // the one-shot's status.json first: the supervisor writes Starting BEFORE the wait,
    // and a stale waiting document would make the cross-check read the same file twice.
    std::fs::remove_file(&status_path).unwrap();
    let log = tmp.path().join("s11-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    let st_sup = wait_until(Duration::from_secs(10), || {
        matches!(&read_status(&state, bridge),
            Some(s) if s["state"] == serde_json::json!("waiting_for_secret"))
    })
    .then(|| read_status(&state, bridge).unwrap())
    .unwrap_or_else(|| panic!("supervisor never reached waiting_for_secret; stderr: {}", stderr_text(&log)));

    // THE CROSS-CHECK: both doors agree on the §4.4 contract ...
    let enum_wire = serde_json::to_value(BridgeState::WaitingForSecret).unwrap();
    assert_eq!(enum_wire, serde_json::json!("waiting_for_secret"));
    assert_eq!(st_one["state"], enum_wire, "one-shot state must be the enum wire name: {st_one}");
    assert_eq!(
        st_sup["state"], st_one["state"],
        "state wire name must match across both doors"
    );
    assert_eq!(
        st_one["missing"],
        serde_json::json!(["env_file:s11_absent.env", "secret:s11_key"]),
        "one-shot unified missing shape: {st_one}"
    );
    assert_eq!(
        st_sup["missing"], st_one["missing"],
        "unified missing list must match across both doors"
    );
    // ... while the DOCUMENT shapes differ BY DESIGN (pinned so drift is loud):
    // one-shot = minimal {state, missing, at}; supervisor = identity superset.
    let mut one_keys: Vec<&String> = st_one.as_object().unwrap().keys().collect();
    one_keys.sort();
    assert_eq!(
        one_keys,
        vec!["at", "missing", "state"],
        "one-shot status.json is the minimal {{state, missing, at}} shape: {st_one}"
    );
    for key in ["at", "bridge", "bundle_sha256", "degraded", "generation", "missing", "pid", "run_id", "state"] {
        assert!(
            st_sup.as_object().unwrap().contains_key(key),
            "supervisor status.json must carry the identity-block key {key}: {st_sup}"
        );
    }
    assert_eq!(st_sup["generation"], serde_json::json!(0), "waiting is not a session: {st_sup}");
    assert!(st_sup["pid"].is_null(), "no engine while waiting: {st_sup}");
    assert!(
        !state.join("bridges").join(bridge).join("engine.pid").exists(),
        "no engine.pid while waiting"
    );

    // cleanup: stop the supervisor (clean drain stop from the wait state)
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(stop_out.status.code(), Some(0));
    let exit = sup
        .wait(Duration::from_secs(10))
        .expect("supervisor did not exit after stop");
    assert_eq!(exit.code(), Some(0), "stderr: {}", stderr_text(&log));
}

// ---------------------------------------------------------------- S12 status/stop doors

/// T4 hardening (status/stop subcommand hygiene): with nothing running, `status` and `stop`
/// must be precondition refusals (3) with the documented messages — never a crash, never a
/// signal to a stranger (a stale supervisor.pid left by a SIGKILLed supervisor names a dead
/// pid → "not running"). And `stop` while the supervisor sits in `waiting_for_secret` (no
/// engine ever spawned) must drain it cleanly: exit 0, status "stopped", pid files reaped.
#[test]
fn s12_status_and_stop_subcommand_doors() {
    let tmp = TempDir::new("s12");
    let state = tmp.path().join("state");
    let bridge = "sup-s12";
    let state_s = state.display().to_string();
    let dir = state.join("bridges").join(bridge);

    // status with nothing on disk: precondition 3 + the documented message, empty stdout
    let st_out = Command::new(BIN)
        .args(["status", "--state", &state_s, "--bridge", bridge])
        .output()
        .unwrap();
    assert_eq!(st_out.status.code(), Some(3), "status without state must be precondition 3");
    let st_err = String::from_utf8_lossy(&st_out.stderr).to_string();
    assert!(st_err.contains("no status.json"), "{st_err}");
    assert!(st_out.stdout.is_empty(), "status must print nothing without a document");

    // stop with no supervisor.pid: precondition 3 + "not running"
    let sp_out = Command::new(BIN)
        .args(["stop", "--state", &state_s, "--bridge", bridge])
        .output()
        .unwrap();
    assert_eq!(sp_out.status.code(), Some(3));
    let sp_err = String::from_utf8_lossy(&sp_out.stderr).to_string();
    assert!(sp_err.contains("no supervisor.pid") && sp_err.contains("not running"), "{sp_err}");

    // stop with a STALE supervisor.pid (dead pid — a SIGKILLed supervisor leaves it):
    // precondition 3, "not running" — never signal a stranger
    let mut dead = Command::new("/bin/true").stdin(Stdio::null()).spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("supervisor.pid"), format!("{dead_pid}\n")).unwrap();
    let sp_out2 = Command::new(BIN)
        .args(["stop", "--state", &state_s, "--bridge", bridge])
        .output()
        .unwrap();
    assert_eq!(sp_out2.status.code(), Some(3));
    let sp_err2 = String::from_utf8_lossy(&sp_out2.stderr).to_string();
    assert!(sp_err2.contains("is not running"), "{sp_err2}");

    // waiting_for_secret stop: the supervisor IS running (no engine ever spawned) —
    // stop → TERM → clean exit 0 + status stopped + pid files reaped.
    let script = engine_script("exit 0", "echo s12-up", 40);
    let mut b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    b.schema["env"].as_array_mut().unwrap().push(serde_json::json!({"name": "API_KEY", "type": "string"}));
    b.desired["env"].as_object_mut().unwrap().insert("API_KEY".into(), serde_json::json!("secret:s12_key"));
    persist(&state, &b);
    let log = tmp.path().join("s12-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    wait_until(Duration::from_secs(10), || {
        matches!(&read_status(&state, bridge),
            Some(s) if s["state"] == serde_json::json!("waiting_for_secret"))
    })
    .then(|| ())
    .unwrap_or_else(|| panic!("supervisor never reached waiting_for_secret; stderr: {}", stderr_text(&log)));
    assert!(
        !dir.join("engine.pid").exists(),
        "the wait state must never spawn an engine"
    );

    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let stopping: serde_json::Value = serde_json::from_slice(&stop_out.stdout).unwrap();
    assert_eq!(stopping["stopping"], serde_json::json!(sup.pid()), "{stopping}");
    assert_eq!(stopping["bridge"], serde_json::json!(bridge), "{stopping}");
    let exit = sup
        .wait(Duration::from_secs(10))
        .expect("supervisor did not exit after stop");
    assert_eq!(exit.code(), Some(0), "a stopped wait is a clean stop, not a crash; stderr: {}", stderr_text(&log));
    let st = read_status(&state, bridge).expect("status.json after stop");
    assert_eq!(st["state"], serde_json::json!("stopped"), "{st}");
    let detail = st["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("stopped while waiting_for_secret"),
        "the wait-stop detail must name the state: {detail}"
    );
    assert!(!dir.join("engine.pid").exists());
    assert!(!dir.join("supervisor.pid").exists(), "clean exit removes supervisor.pid");

    // the status door now prints the stopped document verbatim, exit 0
    let st2 = Command::new(BIN)
        .args(["status", "--state", &state_s, "--bridge", bridge])
        .output()
        .unwrap();
    assert_eq!(st2.status.code(), Some(0));
    let printed: serde_json::Value = serde_json::from_slice(&st2.stdout).unwrap();
    assert_eq!(printed["state"], serde_json::json!("stopped"), "{printed}");
}

// ---------------------------------------------------------------- T4 W3 prepare-fatal drill

/// T4 review W3: every fatal exit AFTER the StatusWriter exists must leave a TERMINAL
/// stopped status — the prepare-refusal arm used to just eprintln + exit 1, stranding a
/// stale `starting` document. Deterministic trigger: a secret file at mode 0000 fails the
/// §4.4 mode gate with `secret_mode` (NOT `missing_secret` — the file EXISTS), so the
/// first prepare attempt takes the `PrepareError::Failed` arm. The boot validate gate
/// never resolves secrets, so planting the file before boot is race-free.
#[test]
fn s13_prepare_refusal_leaves_a_terminal_stopped_status() {
    // distinct tag: the ignored crash-reset drill also claims "s13"
    let tmp = TempDir::new("s13-prep");
    let state = tmp.path().join("state");
    let bridge = "sup-s13";
    let script = engine_script("exit 0", "echo s13-up", 40);
    let mut b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    b.schema["env"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"name": "API_KEY", "type": "string"}));
    b.desired["env"]
        .as_object_mut()
        .unwrap()
        .insert("API_KEY".into(), serde_json::json!("secret:s13_key"));
    persist(&state, &b);

    // sabotage BEFORE boot: mode 0000 fails the owner-read bit of the §4.4 mode matrix —
    // an ERROR class (secret_mode), never the missing_secret WAIT class.
    let secrets = state.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let key = secrets.join("s13_key");
    std::fs::write(&key, "lem-s13-value").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o000)).unwrap();

    let (status, stderr) = run_supervisor(&state, bridge, Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(1),
        "a prepare refusal is fatal (1), not a wait; stderr: {stderr}"
    );
    assert!(
        stderr.contains("prepare failed"),
        "stderr must name the prepare failure: {stderr}"
    );

    // THE W3 PIN: terminal stopped status — never a stale starting/ready document.
    let st = read_status(&state, bridge)
        .unwrap_or_else(|| panic!("no status.json after the prepare refusal; stderr: {stderr}"));
    assert_eq!(
        st["state"],
        serde_json::json!("stopped"),
        "fatal must leave a TERMINAL status: {st}"
    );
    let detail = st["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("prepare"),
        "the terminal detail must name the prepare failure: {detail}"
    );
    assert!(
        detail.contains("secret"),
        "the terminal detail must carry the resolver failure: {detail}"
    );
    // pre-spawn arm bookkeeping: no engine was ever spawned → pid null, no engine.pid,
    // no session WAL.
    assert!(st["pid"].is_null(), "no engine was spawned: {st}");
    assert!(
        !state.join("bridges").join(bridge).join("engine.pid").exists(),
        "no engine.pid after a prepare refusal"
    );
    assert!(wal_dir_is_empty(&state, bridge), "no session ran");
}

// ---------------------------------------------------------------- T4 W5 symlinked-site drill

/// T4 W5 drill: for every pre-known state site, a planted symlink must make the supervisor
/// REFUSE to run (fatal 1, stderr naming the symlink) — and the victim file must be
/// untouched (never written through, never replaced by the refusal). The boot gate checks
/// all four sites BEFORE any write; the per-site O_NOFOLLOW writes (W5) are the second
/// layer. (The WAL jsonl site is drilled in the internal harness — its per-run filename is
/// only known after prepare, so a binary-level plant would race.)
#[test]
fn s14_symlinked_state_sites_are_refused_and_victims_untouched() {
    for site in ["supervisor.pid", "status.json", "engine.pid", "rendered.argv.json"] {
        let tmp = TempDir::new(&format!("w5-{}", site.replace('.', "_")));
        let state = tmp.path().join("state");
        let bridge = "sup-w5";
        let script = engine_script("exit 0", "echo w5-up", 40);
        let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
        persist(&state, &b);
        let dir = state.join("bridges").join(bridge);
        // the victim lives OUTSIDE the bridge dir — a write-through would land there
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"LEM-W5-VICTIM-DO-NOT-TOUCH").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join(site)).unwrap();

        let (status, stderr) = run_supervisor(&state, bridge, Duration::from_secs(10));
        assert_eq!(
            status.code(),
            Some(1),
            "site {site}: symlinked state must be a fatal refusal; stderr: {stderr}"
        );
        assert!(
            stderr.contains("symlink"),
            "site {site}: stderr must name the symlink refusal: {stderr}"
        );
        // the victim was never written through ...
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"LEM-W5-VICTIM-DO-NOT-TOUCH",
            "site {site}: the victim was written through!"
        );
        // ... and the planted symlink is still in place (refusal, not cleanup-by-rename)
        assert!(
            std::fs::symlink_metadata(dir.join(site))
                .unwrap()
                .file_type()
                .is_symlink(),
            "site {site}: the planted symlink must remain untouched"
        );
    }
}

// ---------------------------------------------------------------- crash-classification boundary

/// §4.2 boundary pin: CRASH_QUICK_S is the PINNED classification floor (not policy) —
/// a session that survives less than it is a "quick crash", the only kind that counts
/// toward crash_loop_limit. The S2/S8 drills use instant exits and CANNOT catch a floor
/// mutation (they park for any floor above ~0), so pin the value here. The behavioral
/// reset boundary (a survivor ≥ CRASH_QUICK_S zeroes the consecutive-quick counter) is
/// the ignored drill below — it needs >10 s of wall time per run.
#[test]
fn crash_quick_s_floor_is_pinned_at_ten_seconds() {
    assert_eq!(lem_bridge::supervisor::CRASH_QUICK_S, 10.0);
}

/// §4.2 crash-counter reset boundary — #[ignore]: proving "a session that survives
/// ≥ CRASH_QUICK_S (10 s) resets the consecutive-quick-crash counter" needs a survivor
/// that stays up >10 s of wall time (this drill runs ~12 s), which the default-gate
/// budget forbids — and the classification (`survived < CRASH_QUICK_S`) is inline in
/// supervise(), NOT factored into a callable boundary function, so it cannot be
/// unit-tested directly either. Drill recipe (what this test proves when run):
/// engine session 1 exits 7 (quick → counter 1); session 2 survives 10.5 s then exits 0
/// (survivor → counter MUST reset to 0); sessions 3+4 exit 7 (counter 1 → 2 → park at
/// crash_loop_limit 2). WITH the reset the park happens at generation 4; WITHOUT it the
/// counter never zeroes and the bridge parks one generation early (3). Repro:
/// `cargo test -p lem-bridge crash_counter_reset_by_a_long_enough_survivor -- --ignored`
#[test]
#[ignore = "needs a >CRASH_QUICK_S (10 s) wall-time survivor session to prove the counter reset; classification is inline in supervise() (not factored out) — see the drill recipe in the doc comment"]
fn crash_counter_reset_by_a_long_enough_survivor() {
    let tmp = TempDir::new("s13");
    let state = tmp.path().join("state");
    let bridge = "sup-s13";
    let count = tmp.path().join("s13-count");
    let script = format!(
        "n=$(cat {count} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {count}; \
         if [ $n -eq 2 ]; then sleep 10.5; exit 0; else exit 7; fi",
        count = count.display()
    );
    let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.05, 0.2, 2.0, 2), 2.0, None);
    persist(&state, &b);

    let (status, stderr) = run_supervisor(&state, bridge, Duration::from_secs(30));
    assert_eq!(status.code(), Some(1), "the park is fatal (1); stderr: {stderr}");
    let st = read_status(&state, bridge).expect("status.json after park");
    assert_eq!(st["state"], serde_json::json!("crash_loop"), "{st}");
    // WITH the reset: the survivor consumes a session WITHOUT counting → park at
    // generation 4. WITHOUT it (counter never zeroed): park at generation 3.
    assert_eq!(
        st["generation"],
        serde_json::json!(4),
        "the long survivor must reset the consecutive-quick counter: {st}"
    );
    let wal_dir = state.join("bridges").join(bridge).join("wal");
    assert_eq!(
        std::fs::read_dir(&wal_dir).unwrap().count(),
        4,
        "one WAL file per session run_id"
    );
}

#[test]
fn s8_clean_but_instant_exits_also_park_the_restart_loop() {
    // T4b smoke finding: `exit 0` in <CRASH_QUICK_S used to restart FOREVER (gen 10+ and
    // climbing). A supervised engine that dies instantly is a crash loop regardless of code.
    let tmp = TempDir::new("s8");
    let state = tmp.path().join("state");
    let bridge = "sup-s8";
    let b = drill_bundle(bridge, sh_args("exit 0"), 0.25, (0.05, 0.2, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let (code, stderr) = {
        let (status, err) = run_supervisor(&state, bridge, Duration::from_secs(10));
        (status.code(), err)
    };
    assert_eq!(
        code,
        Some(1),
        "clean-instant loop must park like any restart storm (fatal 1); stderr: {stderr}"
    );
    let st = read_status(&state, bridge).expect("status.json after park");
    assert_eq!(st["state"], serde_json::json!("crash_loop"), "{st}");
    assert_eq!(st["generation"], serde_json::json!(3), "parked at the limit: {st}");
}

// ---------------------------------------------------------------- T4 review wave

/// Find every live pid whose /proc cmdline carries `marker` (the daemonized pipe-holder
/// outlives the engine that forked it; the drill TERMs them explicitly so no stray
/// holder survives the test).
fn pids_with_cmdline_marker(marker: &str) -> Vec<u32> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if raw
                .split(|b| *b == 0)
                .any(|a| String::from_utf8_lossy(a).contains(marker))
            {
                out.push(pid);
            }
        }
    }
    out
}

/// T4 review CRITICAL-1: a child that daemonized/forked a worker inheriting the stdout/stderr
/// pipe write-ends keeps them open past its own exit — the reader threads never see EOF, so
/// `Disconnected` never arrives and an unbounded post-reap drain would spin forever (the
/// supervisor's stop check would never run again; TERM would be useless). The drain is bounded
/// by `DRAIN_GRACE` (2 s) and polls the stop flag, so BOTH bounds are drilled here:
/// - one-shot (`--once`, no stop flag): the session must END by the grace bound alone;
/// - supervised: after the engine daemonizes, `stop` (TERM) must still be answered promptly.
/// The holder sleeps 8 s (the drill convention's self-cap) — beyond the 5 s deadlines, so an
/// unbounded drain CANNOT pass: pre-fix the session only ends when the holder's pipe write-end
/// finally closes, i.e. after the drill already gave up.
#[test]
fn a_daemon_inheriting_the_pipe_cannot_hang_the_drain() {
    let tmp = TempDir::new("daemon-drain");
    let state = tmp.path().join("state");
    let bridge = "sup-daemon-drain";
    // The backgrounded holder inherits BOTH pipe write-ends (explicit `>&1` plus the
    // inherited stderr); the main engine exits immediately after one line. `exec -a` makes
    // the holder BE the marked `sleep` itself (argv[0] = the unique marker), so the hygiene
    // TERM at the end kills the holder directly — no orphaned child, and the marker scan can
    // never hit a stranger's plain `sleep 8`.
    let marker = format!("lem-drain-holder-{}", std::process::id());
    let script = format!("sh -c 'exec -a {marker} sleep 8' >&1 & echo hi; exit 0");
    let b = drill_bundle(bridge, sh_args(&script), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    // ---- phase 1: one-shot door — the grace bound alone must end the session ----
    let t0 = Instant::now();
    let out = std::process::Command::new(BIN)
        .args([
            "run",
            "--state",
            &state.display().to_string(),
            "--bridge",
            bridge,
            "--once",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "one-shot session hung past the drain grace ({:?}) — CRITICAL-1 regression",
        elapsed
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "one-shot with a cleanly-exiting engine must exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(line["exit_code"], serde_json::json!(0), "{line}");
    assert_eq!(line["crash_class"], serde_json::json!("ok"), "{line}");
    // the one line the engine printed before daemonizing must still be in the WAL
    let raws = wal_raws(&state, bridge);
    assert!(raws.contains(&"hi".to_string()), "the pre-daemon line must persist: {raws:?}");

    // ---- phase 2: supervised door — TERM must still be answered ----
    let log = tmp.path().join("daemon-drain-sup.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    // wait until the engine spawned (ready status carries the pid); the engine daemonizes
    // and exits within ~ms, so the session is in (or past) the bounded drain by then.
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log)));
    assert!(engine_pid > 0, "the ready status must carry the spawned engine pid");
    // let the session reach the post-reap drain (bounded, spinning on the held pipe).
    // 300 ms is far inside the 2 s drain grace, so the stop flag is ALWAYS observed by the
    // drain before the grace bound could end the session on its own.
    std::thread::sleep(Duration::from_millis(300));
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let t1 = Instant::now();
    let exit = sup
        .wait(Duration::from_secs(5))
        .expect("supervisor hung after TERM — the drain never re-checked the stop flag (CRITICAL-1)");
    let elapsed = t1.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "supervisor took {:?} to answer TERM",
        elapsed
    );
    assert_eq!(
        exit.code(),
        Some(0),
        "a TERM-answered stop is clean, not a crash; stderr: {}",
        stderr_text(&log)
    );
    let st = read_status(&state, bridge).expect("status.json after the stop");
    assert_eq!(st["state"], serde_json::json!("stopped"), "{st}");

    // ---- hygiene: end the daemonized holders explicitly (they sleep 8 s) ----
    for pid in pids_with_cmdline_marker(&marker) {
        if let Some(p) = rustix::process::Pid::from_raw(pid as i32) {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
        }
    }
    assert!(
        wait_until(Duration::from_secs(2), || !proc_cmdline_contains(&marker)),
        "the daemonized holder outlived the drill"
    );
}

// ---------------------------------------------------------------- P2/T5 durability drills

/// P2/T5 durability drill: SIGKILL the supervisor MID-STREAM. The WAL must hold
/// ONLY complete, valid records (no phantoms, no partial JSON), seq must be
/// contiguous from 1, and the successor must start fresh (the flock died with the
/// killed process) with `runs()` showing old + new run ids. The torn-tail flag is
/// tolerated true OR false (kill timing decides it); what is NOT tolerated is a
/// record the reader cannot explain, or a count that disagrees with the physical
/// newline-terminated lines on disk.
#[test]
fn kill9_mid_stream_leaves_no_phantom_records() {
    let tmp = TempDir::new("kill9");
    let state = tmp.path().join("state");
    let bridge = "sup-kill9";
    // chatty bounded engine: one line every 50 ms, 400-line cap (20 s ceiling —
    // the ChildGuard safety net and the explicit TERM below bound it either way)
    let script = "i=0; while [ $i -lt 400 ]; do echo kill9-line-$i; sleep 0.05; i=$((i+1)); done";
    let b = drill_bundle(bridge, sh_args(&script), 1.0, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let dir = state.join("bridges").join(bridge);
    let wal_dir = dir.join("wal");
    let log_a = tmp.path().join("kill9-a.stderr");
    let mut sup_a = ChildGuard::new(spawn_supervisor(&state, bridge, &log_a));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log_a)));

    // wait until ≥ 5 records are physically on disk — per-record durability: the
    // unbuffered writes hit the file as they are ingested (a buffered writer would
    // time this out instead — that is exactly what this wait pins)
    assert!(
        wait_until(Duration::from_secs(10), || wal_complete_lines(&wal_dir) >= 5),
        "the WAL never showed ≥ 5 complete lines; stderr: {}",
        stderr_text(&log_a)
    );

    // SIGKILL (not TERM) mid-stream: no userspace cleanup runs.
    if let Some(p) = rustix::process::Pid::from_raw(sup_a.pid() as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
    }
    let a_exit = sup_a
        .wait(Duration::from_secs(5))
        .expect("A did not exit after SIGKILL");
    assert_eq!(a_exit.signal(), Some(9), "A must have died by SIGKILL: {a_exit:?}");

    // the orphaned engine: its pipe read-end died with the supervisor, so its next
    // echo gets SIGPIPE — but do not rely on that: TERM + bounded wait (s10 pattern)
    if let Some(p) = rustix::process::Pid::from_raw(engine_pid as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
    }
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(engine_pid)),
        "the orphaned engine did not die"
    );

    // exactly one run so far
    let run_ids = lem_bridge::wal::runs(&state, bridge);
    assert_eq!(run_ids.len(), 1, "expected exactly one run: {run_ids:?}");
    let run_a = run_ids[0].clone();

    // manual scan: complete lines = newline-terminated segments. The final segment
    // is EITHER the empty string after a trailing '\n' OR the torn tail — never a
    // record either way. Every complete line must be valid JSON carrying this run's
    // id, and seq must be contiguous from 1 (no phantoms, no holes).
    let bytes = std::fs::read(wal_dir.join(format!("{run_a}.jsonl"))).unwrap();
    assert!(!bytes.is_empty(), "the WAL must hold the streamed records");
    let ends_nl = *bytes.last().unwrap() == b'\n';
    let mut complete: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    complete.pop(); // trailing empty segment (ends_nl) or the torn tail (!ends_nl)
    let torn_len = if ends_nl {
        0
    } else {
        bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(bytes.len(), |i| bytes.len() - i - 1)
    };
    for (i, line) in complete.iter().enumerate() {
        let s = std::str::from_utf8(line)
            .unwrap_or_else(|e| panic!("complete line {} is not UTF-8: {e}", i + 1));
        let v: serde_json::Value = serde_json::from_str(s)
            .unwrap_or_else(|e| panic!("complete line {} is not valid JSON ({e}): {s}", i + 1));
        assert_eq!(
            v["run_id"],
            serde_json::json!(run_a),
            "line {} carries a foreign run_id",
            i + 1
        );
        assert_eq!(
            v["seq"],
            serde_json::json!(i as u64 + 1),
            "seq must be contiguous from 1 (line {})",
            i + 1
        );
    }

    // the reader agrees with the manual scan — exactly, tail flag and bytes included
    let reader = lem_bridge::wal::WalReader::open(&state, bridge, &run_a).unwrap();
    assert_eq!(
        reader.truncated_tail(),
        !ends_nl,
        "the torn-tail flag must match the physical file"
    );
    if !ends_nl {
        assert_eq!(reader.truncated_tail_bytes(), torn_len as u64);
    }
    let recs = reader
        .records()
        .expect("the killed session's WAL must replay cleanly");
    assert_eq!(
        recs.len(),
        complete.len(),
        "the reader recovers exactly the complete lines"
    );
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(r.seq, i as u64 + 1, "seq contiguous at record {i}");
        assert_eq!(r.run_id, run_a);
        if r.kind == RecordKind::Gap {
            continue; // an incidental gap under load is still a valid record
        }
        assert!(
            r.raw.starts_with("kill9-line-"),
            "unexpected raw at record {i}: {}",
            r.raw
        );
    }

    // successor starts fresh: the lock died with A (flock), the stale engine.pid is
    // removed by B's boot (s10 pattern), and a NEW run id appears alongside A's.
    // Poll for a FRESH engine.pid, NOT wait_ready: A's stale status.json still says
    // "ready" with the OLD pid and would false-pass (s10 note).
    let log_b = tmp.path().join("kill9-b.stderr");
    let mut sup_b = ChildGuard::new(spawn_supervisor(&state, bridge, &log_b));
    let fresh = wait_until(Duration::from_secs(10), || {
        read_pid(&state, bridge)
            .map(|p| p != engine_pid)
            .unwrap_or(false)
    });
    assert!(
        fresh,
        "the successor never spawned a fresh engine; stderr: {}",
        stderr_text(&log_b)
    );
    let engine_pid_b = read_pid(&state, bridge).expect("fresh engine.pid");
    let run_b = wait_until(Duration::from_secs(10), || {
        read_status(&state, bridge)
            .and_then(|s| s["run_id"].as_str().map(str::to_string))
            .is_some_and(|r| r != run_a)
    })
    .then(|| {
        read_status(&state, bridge)
            .unwrap()
            .get("run_id")
            .and_then(|v| v.as_str().map(str::to_string))
            .expect("a status with a foreign run_id must carry one")
    })
    .expect("the successor never published a new run_id");
    assert_ne!(run_b, run_a);

    // let B stream a few lines so its WAL is non-trivial, then stop it cleanly
    assert!(
        wait_until(Duration::from_secs(10), || wal_complete_lines(&wal_dir) >= 8),
        "B's WAL never grew; stderr: {}",
        stderr_text(&log_b)
    );
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let b_exit = sup_b
        .wait(Duration::from_secs(10))
        .expect("B did not exit after stop");
    assert_eq!(b_exit.code(), Some(0), "stderr: {}", stderr_text(&log_b));

    // runs() shows old + new; A's WAL is unchanged by B; B replays cleanly
    let run_ids = lem_bridge::wal::runs(&state, bridge);
    assert_eq!(
        run_ids.len(),
        2,
        "runs() must show the killed run + the successor: {run_ids:?}"
    );
    assert!(run_ids.contains(&run_a) && run_ids.contains(&run_b));
    let recs_a = lem_bridge::wal::WalReader::open(&state, bridge, &run_a)
        .unwrap()
        .records()
        .unwrap();
    assert_eq!(recs_a.len(), complete.len(), "A's WAL must be unchanged by B");
    let recs_b = lem_bridge::wal::WalReader::open(&state, bridge, &run_b)
        .unwrap()
        .records()
        .unwrap();
    assert!(!recs_b.is_empty());
    assert!(recs_b.iter().all(|r| r.run_id == run_b && r.engine_id == bridge));

    // no orphans: both engines gone, B's clean stop cleared its pid records
    assert!(proc_gone(engine_pid));
    assert!(!pid_alive(engine_pid_b), "B's engine must be gone after the drain");
    assert!(!dir.join("engine.pid").exists());
    assert!(!dir.join("supervisor.pid").exists());
}

/// P2/T6 replay drill (PLAN-02 exit #1 "replay by run id"): SIGKILL the
/// supervisor mid-stream (the kill9_mid_stream machinery), then REPLAY the killed
/// run through the T6 driver and demand equality with the physical WAL:
/// replayed count == WalReader complete count, `dupes_dropped == 0` (the writer
/// never duplicated on a clean flush), and NO record lost vs the physical
/// newline-terminated lines. Then plant an artificial exact-duplicate line + a
/// torn tail and replay again: `dupes_dropped == 1`, the record set still equals
/// the physical distinct keys, and first-wins leaves the stream byte-identical.
#[test]
fn replay_after_kill9_matches_live_stream() {
    let tmp = TempDir::new("replay9");
    let state = tmp.path().join("state");
    let bridge = "sup-replay9";
    // chatty bounded engine: one line every 50 ms, 200-line cap (10 s ceiling)
    let script = "i=0; while [ $i -lt 200 ]; do echo replay9-line-$i; sleep 0.05; i=$((i+1)); done";
    let b = drill_bundle(bridge, sh_args(&script), 1.0, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let wal_dir = state.join("bridges").join(bridge).join("wal");
    let log_a = tmp.path().join("replay9-a.stderr");
    let mut sup_a = ChildGuard::new(spawn_supervisor(&state, bridge, &log_a));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log_a)));

    // per-record durability: ≥ 5 records physically on disk before the kill
    assert!(
        wait_until(Duration::from_secs(10), || wal_complete_lines(&wal_dir) >= 5),
        "the WAL never showed ≥ 5 complete lines; stderr: {}",
        stderr_text(&log_a)
    );

    // SIGKILL (not TERM) mid-stream: no userspace cleanup runs.
    if let Some(p) = rustix::process::Pid::from_raw(sup_a.pid() as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
    }
    let a_exit = sup_a
        .wait(Duration::from_secs(5))
        .expect("A did not exit after SIGKILL");
    assert_eq!(a_exit.signal(), Some(9), "A must have died by SIGKILL: {a_exit:?}");

    // the orphaned engine: TERM + bounded wait (kill9 pattern)
    if let Some(p) = rustix::process::Pid::from_raw(engine_pid as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
    }
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(engine_pid)),
        "the orphaned engine did not die"
    );

    // exactly one run so far
    let run_ids = lem_bridge::wal::runs(&state, bridge);
    assert_eq!(run_ids.len(), 1, "expected exactly one run: {run_ids:?}");
    let run_a = run_ids[0].clone();

    // physical ground truth: complete (newline-terminated) lines, seq/raw pairs
    let bytes = std::fs::read(wal_dir.join(format!("{run_a}.jsonl"))).unwrap();
    assert!(!bytes.is_empty(), "the WAL must hold the streamed records");
    let ends_nl = *bytes.last().unwrap() == b'\n';
    let mut complete: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    complete.pop(); // trailing empty segment (ends_nl) or the torn tail (!ends_nl)
    let torn_len = if ends_nl {
        0
    } else {
        bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(bytes.len(), |i| bytes.len() - i - 1)
    };
    let mut physical: Vec<(u64, String)> = Vec::new();
    for (i, line) in complete.iter().enumerate() {
        let s = std::str::from_utf8(line)
            .unwrap_or_else(|e| panic!("complete line {} is not UTF-8: {e}", i + 1));
        let v: serde_json::Value = serde_json::from_str(s)
            .unwrap_or_else(|e| panic!("complete line {} is not valid JSON ({e}): {s}", i + 1));
        assert_eq!(v["run_id"], serde_json::json!(run_a));
        assert_eq!(v["seq"], serde_json::json!(i as u64 + 1), "seq contiguous at line {}", i + 1);
        physical.push((
            v["seq"].as_u64().unwrap(),
            v["raw"].as_str().unwrap().to_string(),
        ));
    }

    // REPLAY the killed run: equality with the physical WAL, exactly.
    let r1 = lem_bridge::replay(&state, bridge, &run_a)
        .expect("the killed run's WAL must replay cleanly");
    assert_eq!(
        r1.records().len(),
        physical.len(),
        "replayed count == complete physical line count (no record lost)"
    );
    assert_eq!(
        r1.stats().dupes_dropped, 0,
        "the writer never duplicated on a clean flush: {:?}",
        r1.stats()
    );
    assert_eq!(
        r1.stats().torn_tail,
        !ends_nl,
        "the torn-tail flag must match the physical file"
    );
    if !ends_nl {
        assert_eq!(r1.stats().truncated_tail_bytes, torn_len as u64);
    }
    let replayed: Vec<(u64, String)> = r1
        .records()
        .iter()
        .map(|x| (x.seq, x.raw.clone()))
        .collect();
    assert_eq!(
        replayed, physical,
        "(seq, raw) pairs match the physical lines, in order"
    );
    assert!(
        r1.records().iter().all(|x| x.run_id == run_a && x.engine_id == bridge),
        "every replayed record carries this run's identity"
    );

    // plant an artificial exact-duplicate of the LAST complete line + a torn tail
    // (a double-write + a crash mid-append), then replay again.
    let last_line = complete.last().expect("≥ 5 lines were on disk before the kill");
    let planted_tail = b"{\"seq\":99,\"raw\":\"planted-torn";
    // T6 review M3: the post-kill part may itself end in a torn tail — appending blindly
    // would concatenate the planted line onto those torn bytes and mint a corrupt
    // COMPLETE record (CorruptLine instead of the planted-dupe path under test).
    // Normalize the part to its complete lines before planting.
    let part_path = wal_dir.join(format!("{run_a}.jsonl"));
    let mut normalized: Vec<u8> = Vec::new();
    for l in &complete {
        normalized.extend_from_slice(l);
        normalized.push(b'\n');
    }
    std::fs::write(&part_path, &normalized).unwrap();
    let mut appended = Vec::new();
    appended.extend_from_slice(last_line);
    appended.push(b'\n');
    appended.extend_from_slice(planted_tail);
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().append(true).open(&part_path).unwrap();
    f.write_all(&appended).unwrap();
    f.flush().unwrap();

    let r2 = lem_bridge::replay(&state, bridge, &run_a)
        .expect("the planted dupe + torn tail must replay, not error");
    assert_eq!(
        r2.stats().dupes_dropped, 1,
        "the planted exact duplicate is dropped first-wins: {:?}",
        r2.stats()
    );
    assert_eq!(
        r2.records().len(),
        physical.len(),
        "the record set still equals the physical distinct keys"
    );
    assert!(r2.stats().torn_tail, "the planted torn tail must be flagged");
    assert_eq!(r2.stats().truncated_tail_bytes, planted_tail.len() as u64);
    let replayed2: Vec<(u64, String)> = r2
        .records()
        .iter()
        .map(|x| (x.seq, x.raw.clone()))
        .collect();
    assert_eq!(
        replayed2, physical,
        "first-wins: the planted dupe leaves the stream byte-identical"
    );

    // no orphans: the engine died before the replays, the supervisor was reaped
    assert!(proc_gone(engine_pid));
}

/// P2/T5 (review carry-over; PLAN-02 exit #5): two supervised bridges under ONE
/// state root running SIMULTANEOUSLY — WAL dirs and status documents stay separate,
/// `runs()` listings are disjoint, no record crosses over, both replay cleanly, and
/// a clean stop of both leaves no orphans.
#[test]
fn concurrent_two_bridges_no_collision() {
    let tmp = TempDir::new("conc2");
    let state = tmp.path().join("state");
    let bridge_a = "conc-chatty"; // chatty: a line every 20 ms
    let bridge_b = "conc-slow"; // slow: a line every 500 ms (gap markers ride along)
    // bounded engines (16 s / 20 s ceilings): they must outlive the ~2-4 s overlap
    // so neither supervisor restarts into a second run before the stop
    let script_a = "i=0; while [ $i -lt 800 ]; do echo conc-a-$i; sleep 0.02; i=$((i+1)); done";
    let script_b = "i=0; while [ $i -lt 40 ]; do echo conc-b-$i; sleep 0.5; i=$((i+1)); done";
    let b_a = drill_bundle(bridge_a, sh_args(&script_a), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    let b_b = drill_bundle(bridge_b, sh_args(&script_b), 0.25, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b_a);
    persist(&state, &b_b);

    let log_a = tmp.path().join("conc2-a.stderr");
    let log_b = tmp.path().join("conc2-b.stderr");
    let mut sup_a = ChildGuard::new(spawn_supervisor(&state, bridge_a, &log_a));
    let mut sup_b = ChildGuard::new(spawn_supervisor(&state, bridge_b, &log_b));
    let pid_a = wait_ready(&state, bridge_a, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("A never became ready; stderr: {}", stderr_text(&log_a)));
    let pid_b = wait_ready(&state, bridge_b, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("B never became ready; stderr: {}", stderr_text(&log_b)));
    assert_ne!(pid_a, pid_b);

    // let both streams run SIMULTANEOUSLY until each has a meaningful volume
    // (A: ≥ 100 lines ≈ 2 s; B: ≥ 4 lines ≈ 2 s — bounded poll, no fixed sleep)
    let dir_a = state.join("bridges").join(bridge_a);
    let dir_b = state.join("bridges").join(bridge_b);
    let wal_a = dir_a.join("wal");
    let wal_b = dir_b.join("wal");
    assert!(
        wait_until(Duration::from_secs(15), || {
            wal_complete_lines(&wal_a) >= 100 && wal_complete_lines(&wal_b) >= 4
        }),
        "the concurrent streams never reached volume; A stderr: {} B stderr: {}",
        stderr_text(&log_a),
        stderr_text(&log_b)
    );
    // both supervisors still alive mid-flight (a crash would restart into a 2nd run)
    assert!(
        sup_a.try_wait().is_none(),
        "A exited early; stderr: {}",
        stderr_text(&log_a)
    );
    assert!(
        sup_b.try_wait().is_none(),
        "B exited early; stderr: {}",
        stderr_text(&log_b)
    );

    // WAL dirs separate; runs() listings disjoint; exactly one run each
    let runs_a = lem_bridge::wal::runs(&state, bridge_a);
    let runs_b = lem_bridge::wal::runs(&state, bridge_b);
    assert_eq!(runs_a.len(), 1, "A must have exactly one run: {runs_a:?}");
    assert_eq!(runs_b.len(), 1, "B must have exactly one run: {runs_b:?}");
    assert!(
        runs_a.iter().all(|r| !runs_b.contains(r)),
        "run ids must not collide: {runs_a:?} vs {runs_b:?}"
    );
    // each wal dir holds only its own run's file(s) — no cross writes
    assert_eq!(
        std::fs::read_dir(&wal_a).unwrap().count(),
        runs_a.len(),
        "A's wal dir holds foreign files"
    );
    assert_eq!(
        std::fs::read_dir(&wal_b).unwrap().count(),
        runs_b.len(),
        "B's wal dir holds foreign files"
    );

    // no record crosses over: every record carries its own bridge's identity
    let recs_a = lem_bridge::wal::WalReader::open(&state, bridge_a, &runs_a[0])
        .unwrap()
        .records()
        .unwrap();
    assert!(recs_a.len() >= 100);
    assert!(recs_a
        .iter()
        .all(|r| r.engine_id == bridge_a && r.run_id == runs_a[0]));
    assert!(recs_a.iter().all(|r| {
        r.kind == RecordKind::Gap || r.raw.starts_with("conc-a-")
    }));
    let recs_b = lem_bridge::wal::WalReader::open(&state, bridge_b, &runs_b[0])
        .unwrap()
        .records()
        .unwrap();
    assert!(recs_b
        .iter()
        .all(|r| r.engine_id == bridge_b && r.run_id == runs_b[0]));
    // B's slow cadence (0.5 s) against the 0.25 s heartbeat MUST surface gap markers
    assert!(
        recs_b.iter().any(|r| r.kind == RecordKind::Gap),
        "B's silence must surface as gap markers"
    );
    assert!(recs_b.iter().all(|r| {
        r.kind == RecordKind::Gap || r.raw.starts_with("conc-b-")
    }));

    // status documents independent: each carries its OWN pid + run id
    let st_a = read_status(&state, bridge_a).expect("A status");
    let st_b = read_status(&state, bridge_b).expect("B status");
    assert_eq!(st_a["pid"], serde_json::json!(pid_a));
    assert_eq!(st_b["pid"], serde_json::json!(pid_b));
    assert_eq!(st_a["run_id"], serde_json::json!(runs_a[0]));
    assert_eq!(st_b["run_id"], serde_json::json!(runs_b[0]));

    // clean stop of both: drain → exit 0, pid records cleared, engines gone
    let stop_a = stop_supervisor(&state, bridge_a);
    assert_eq!(
        stop_a.status.code(),
        Some(0),
        "stop A failed: {}",
        String::from_utf8_lossy(&stop_a.stderr)
    );
    let stop_b = stop_supervisor(&state, bridge_b);
    assert_eq!(
        stop_b.status.code(),
        Some(0),
        "stop B failed: {}",
        String::from_utf8_lossy(&stop_b.stderr)
    );
    let ea = sup_a
        .wait(Duration::from_secs(10))
        .expect("A did not exit after stop");
    assert_eq!(ea.code(), Some(0), "A stderr: {}", stderr_text(&log_a));
    let eb = sup_b
        .wait(Duration::from_secs(10))
        .expect("B did not exit after stop");
    assert_eq!(eb.code(), Some(0), "B stderr: {}", stderr_text(&log_b));

    // no orphans: both engines reaped by their sessions, pid records cleared
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(pid_a)),
        "A's engine orphaned"
    );
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(pid_b)),
        "B's engine orphaned"
    );
    assert!(!dir_a.join("engine.pid").exists());
    assert!(!dir_b.join("engine.pid").exists());
    assert!(!dir_a.join("supervisor.pid").exists());
    assert!(!dir_b.join("supervisor.pid").exists());
    // both still replay cleanly after the stop
    let recs_a2 = lem_bridge::wal::WalReader::open(&state, bridge_a, &runs_a[0])
        .unwrap()
        .records()
        .unwrap();
    assert!(recs_a2.len() >= recs_a.len());
    let recs_b2 = lem_bridge::wal::WalReader::open(&state, bridge_b, &runs_b[0])
        .unwrap()
        .records()
        .unwrap();
    assert!(recs_b2.len() >= recs_b.len());
}

// ---------------------------------------------------------------- P2/T5 WAL rotation durability

/// Scan the wal dir into `(part_no, path, size, bytes)` sorted by part number.
/// Part numbers: 1 = base `<run>.jsonl`, n ≥ 2 = `<run>.jsonl.<n>` (the writer's
/// only two shapes — anything else here is drill noise and ignored).
fn wal_parts(dir: &Path) -> Vec<(u32, PathBuf, u64, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(u32, PathBuf, u64, Vec<u8>)> = Vec::new();
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let no: u32 = if let Some(run) = name.strip_suffix(".jsonl") {
            if run.is_empty() {
                continue;
            }
            1
        } else {
            let Some(pos) = name.rfind(".jsonl.") else {
                continue;
            };
            let num = &name[pos + ".jsonl.".len()..];
            if !num.bytes().all(|b| b.is_ascii_digit()) || num.len() > 1 && num.starts_with('0') {
                continue;
            }
            num.parse().unwrap_or(0)
        };
        if no < 1 {
            continue;
        }
        let Ok(bytes) = std::fs::read(e.path()) else {
            continue;
        };
        let size = bytes.len() as u64;
        out.push((no, e.path(), size, bytes));
    }
    out.sort_by_key(|(no, _, _, _)| *no);
    out
}

/// Complete (newline-terminated) line count of one part's bytes: every `\n` byte
/// terminates exactly one line; an unterminated trailing segment (torn tail) is
/// not counted. (No trailing-newline adjustment: counting `\n` bytes is exact.)
fn complete_lines_of(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b == b'\n').count()
}

/// RAII: restore a wal dir made read-only by a drill (TempDir cleanup and the next
/// boot both need it writable — a panicked drill must not leak a 0500 dir into /tmp).
struct WalDirWritableGuard(PathBuf);
impl Drop for WalDirWritableGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

/// P2/T5 target 1 — ROTATION CRASH WINDOW: SIGKILL the supervisor DURING heavy
/// rotation (the 1 MiB §4.4 floor cap + a fast ~4 KiB-line stream ⇒ a part rotates
/// every ~245 records). After the kill, `WalReader` over the interrupted run must:
/// never yield a partial record (every line it yields is a complete, valid §6
/// record), tolerate a torn tail ONLY in the CURRENT newest part (a torn tail
/// anywhere else is a hard error the reader enforces at open), and never rewind
/// seq. Part-shape invariants pinned here: numbers are contiguous 1..=N (rotation
/// only ever opens `part+1`), every non-last part is ≥ cap and line-terminated
/// (rotated parts are synced + closed complete by construction), and a ZERO-BYTE
/// part can only be the NEWEST one — the writer's only open→first-write window
/// (open creates the file, the crossing record is the next syscall) leaves the
/// freshly opened part newest; a zero-byte part in the middle is unreachable and
/// would be drill evidence of a writer bug.
#[test]
fn kill9_during_heavy_rotation_leaves_recoverable_parts() {
    let tmp = TempDir::new("kill9rot");
    let state = tmp.path().join("state");
    let bridge = "sup-kill9rot";
    const CAP: u64 = 1 << 20; // the §4.4 validation floor — the smallest enforceable cap
    // ~4 KiB raw per line (max_line_bytes 4096 keeps the raw intact), 2 ms cadence,
    // 1200 lines ≈ 5 MiB of WAL ≈ 5 parts at the cap: rotation fires repeatedly
    // while the kill lands, so the drill runs through several rotation windows.
    let script = "pad=$(head -c 4000 /dev/zero | tr '\\0' 'x'); i=0; while [ $i -lt 1200 ]; do echo \"$pad\"; sleep 0.002; i=$((i+1)); done";
    let b = drill_bundle_cap(bridge, sh_args(&script), 300.0, (0.1, 1.0, 2.0, 3), 2.0, None, CAP);
    persist(&state, &b);

    let dir = state.join("bridges").join(bridge);
    let wal_dir = dir.join("wal");
    let log_a = tmp.path().join("kill9rot.stderr");
    let mut sup_a = ChildGuard::new(spawn_supervisor(&state, bridge, &log_a));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log_a)));

    // wait until at least TWO rotations happened: part 1 full (≥ cap) and ≥ 3 part
    // files on disk — the kill then lands deep inside the rotation regime.
    assert!(
        wait_until(Duration::from_secs(30), || {
            let parts = wal_parts(&wal_dir);
            parts.len() >= 3 && parts.first().is_some_and(|(_, _, s, _)| *s >= CAP)
        }),
        "the WAL never reached 3 rotated parts; stderr: {}",
        stderr_text(&log_a)
    );

    // SIGKILL (not TERM) mid-rotation: no userspace cleanup runs.
    if let Some(p) = rustix::process::Pid::from_raw(sup_a.pid() as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
    }
    let a_exit = sup_a
        .wait(Duration::from_secs(5))
        .expect("A did not exit after SIGKILL");
    assert_eq!(a_exit.signal(), Some(9), "A must have died by SIGKILL: {a_exit:?}");

    // the orphaned engine: its pipe read-end died with the supervisor (next echo →
    // SIGPIPE), but do not rely on that: TERM + bounded wait (kill9/s10 pattern).
    if let Some(p) = rustix::process::Pid::from_raw(engine_pid as i32) {
        let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
    }
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(engine_pid)),
        "the orphaned engine did not die"
    );

    let run_ids = lem_bridge::wal::runs(&state, bridge);
    assert_eq!(run_ids.len(), 1, "expected exactly one run: {run_ids:?}");
    let run = run_ids[0].clone();

    // the reader over the interrupted run: open must SUCCEED (a torn tail outside
    // the last part is a hard error the reader enforces at open — so a successful
    // open already pins "torn tail only in the newest part"), and the scan must
    // yield every complete line and nothing else (no partial record, ever).
    let reader =
        lem_bridge::wal::WalReader::open(&state, bridge, &run).expect("the interrupted WAL must open");
    // the tail flag/bytes are an OPEN-time snapshot — read them before `records()`
    // consumes the reader (they stay valid across iteration by contract)
    let tail_flag = reader.truncated_tail();
    let tail_bytes = reader.truncated_tail_bytes();
    let recs = reader
        .records()
        .expect("the interrupted run must never yield a partial record or rewind seq");

    // part-shape invariants
    let parts = wal_parts(&wal_dir);
    assert!(!parts.is_empty());
    for (i, (no, _, _, _)) in parts.iter().enumerate() {
        assert_eq!(
            *no,
            i as u32 + 1,
            "part numbers must be contiguous 1..=N (rotation only opens part+1)"
        );
    }
    let last_no = parts.last().unwrap().0;
    let mut complete_total = 0usize;
    for (no, _path, size, bytes) in &parts {
        complete_total += complete_lines_of(bytes);
        if *no != last_no {
            assert!(
                *size >= CAP,
                "rotated part {no} closed below the cap: {size}"
            );
            assert_eq!(
                bytes.last(),
                Some(&b'\n'),
                "rotated part {no} must be line-terminated (closed complete by construction)"
            );
        }
        if bytes.is_empty() {
            assert_eq!(
                *no, last_no,
                "a zero-byte part can only be the NEWEST one (the open→first-write window); a zero-byte part {no} in the middle is a writer bug"
            );
        }
    }

    // the torn-tail flag must match the physical last part — and nothing else
    let last_bytes = &parts.last().unwrap().3;
    let ends_nl = last_bytes.last() == Some(&b'\n');
    assert_eq!(
        tail_flag,
        !ends_nl,
        "the torn-tail flag must match the physical newest part"
    );
    if !ends_nl {
        let torn = last_bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(last_bytes.len(), |i| last_bytes.len() - i - 1);
        assert_eq!(tail_bytes, torn as u64);
    }

    // every complete physical line was recovered, seq contiguous from 1 (no
    // phantoms, no holes, no rewind — heartbeat 300 s rules out gap markers)
    assert_eq!(
        recs.len(),
        complete_total,
        "the reader recovers exactly the complete lines on disk"
    );
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(r.seq, i as u64 + 1, "seq contiguous from 1 at record {i}");
        assert_eq!(r.run_id, run);
    }
    assert!(
        recs.len() >= 2 * 245,
        "the drill must have streamed through ≥ 2 full parts before the kill, got {}",
        recs.len()
    );
}

/// P2/T5 target 6 — CONCURRENT READER DURING A LIVE SESSION: while the supervised
/// engine streams, `WalReader::open` + iterate the LIVE run, then re-open after a
/// clean stop → complete. Reader-vs-writer consistency, pinned here: the writer is
/// APPEND-ONLY + unbuffered + sync-at-closeout. A regular-file `read()` at the
/// append position returns EOF immediately (it does NOT tail like a pipe), so a
/// reader opened mid-session converges on a CONSISTENT PREFIX of the run — every
/// record it yields is complete and valid, and the prefix never rewrites. A torn
/// tail mid-read is possible by design only if the writer is mid-`write()` at that
/// instant (the crash drills pin that damage); the torn-tail FLAG is an open-time
/// snapshot. After a clean stop, a fresh open sees every line complete: no torn
/// tail, records == physical complete lines, and the snapshot is exactly the
/// prefix the live reader saw.
#[test]
fn live_wal_reader_mid_read_then_complete_after_stop() {
    let tmp = TempDir::new("liveread");
    let state = tmp.path().join("state");
    let bridge = "sup-liveread";
    // 600 lines × 20 ms ≈ 12 s engine; heartbeat 300 s → no gap markers, seq stays
    // contiguous from 1.
    let script = "i=0; while [ $i -lt 600 ]; do echo live-read-line-$i; sleep 0.02; i=$((i+1)); done";
    let b = drill_bundle(bridge, sh_args(&script), 300.0, (0.1, 1.0, 2.0, 3), 2.0, None);
    persist(&state, &b);

    let log = tmp.path().join("liveread.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log)));

    let run_ids = lem_bridge::wal::runs(&state, bridge);
    assert_eq!(run_ids.len(), 1, "exactly one live run: {run_ids:?}");
    let run = run_ids[0].clone();
    let wal_dir = state.join("bridges").join(bridge).join("wal");

    // (A) live open: must succeed whatever the tail state is at this instant.
    let live = lem_bridge::wal::WalReader::open(&state, bridge, &run)
        .expect("a live WAL must open (torn tail at open is tolerated, never an error)");
    assert_eq!(live.parts(), 1, "no rotation at the 64 MiB default cap");
    let live_tail_at_open = live.truncated_tail(); // either value is legal; not asserted

    // (B) mid-read snapshot: wait for a non-trivial stream, then open + drain while
    // the engine is still streaming. Regular-file EOF semantics: the snapshot ends
    // at the writer's current position — never an error, never a partial record.
    assert!(
        wait_until(Duration::from_secs(10), || wal_complete_lines(&wal_dir) >= 40),
        "the live WAL never grew; stderr: {}",
        stderr_text(&log)
    );
    let snap = lem_bridge::wal::WalReader::open(&state, bridge, &run)
        .expect("the live WAL must open mid-stream");
    let snap_tail_at_open = snap.truncated_tail();
    let snap_recs = snap
        .records()
        .expect("a mid-read snapshot must never yield a hard error or a partial record");
    assert!(
        snap_recs.len() >= 30,
        "the snapshot should hold the streamed prefix, got {}",
        snap_recs.len()
    );
    for (i, r) in snap_recs.iter().enumerate() {
        assert_eq!(r.seq, i as u64 + 1, "snapshot seq contiguous from 1 at record {i}");
        assert_eq!(r.run_id, run);
    }
    let _ = live_tail_at_open;

    // (C) stop cleanly — the writer's close-out syncs the part; every line lands
    // newline-terminated. A short sleep first: the engine keeps streaming (~20 ms/
    // line) so the final run MUST have grown past the snapshot.
    std::thread::sleep(Duration::from_millis(200));
    let stop_out = stop_supervisor(&state, bridge);
    assert_eq!(
        stop_out.status.code(),
        Some(0),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let sup_exit = sup
        .wait(Duration::from_secs(15))
        .expect("supervisor did not exit after stop");
    assert_eq!(sup_exit.code(), Some(0), "stderr: {}", stderr_text(&log));
    let status = read_status(&state, bridge).expect("status.json must survive");
    assert_eq!(status["state"], serde_json::json!("stopped"), "{status}");
    assert!(proc_gone(engine_pid), "the drained engine must be gone after the stop");
    assert!(
        !state.join("bridges").join(bridge).join("engine.pid").exists(),
        "the clean stop must clear engine.pid"
    );

    // (D) post-stop re-open: complete, no torn tail, and the live snapshot is
    // exactly its prefix (append-only: nothing rewritten, nothing lost).
    let final_reader = lem_bridge::wal::WalReader::open(&state, bridge, &run).unwrap();
    assert!(
        !final_reader.truncated_tail(),
        "a clean stop leaves every line complete"
    );
    let final_recs = final_reader.records().unwrap();
    let physical = wal_complete_lines(&wal_dir);
    assert_eq!(
        final_recs.len(),
        physical,
        "the replayed records must equal the physical complete lines"
    );
    assert!(
        final_recs.len() > snap_recs.len() && final_recs.len() >= 30,
        "the run must have grown past the snapshot, got {} vs snapshot {}",
        final_recs.len(),
        snap_recs.len()
    );
    assert_eq!(
        &final_recs[..snap_recs.len()],
        &snap_recs[..],
        "the mid-read snapshot must be exactly the final run's prefix"
    );
    for (i, r) in final_recs.iter().enumerate() {
        assert_eq!(r.seq, i as u64 + 1, "seq contiguous from 1 at record {i}");
        assert_eq!(r.run_id, run);
    }
    let _ = snap_tail_at_open; // open-time snapshot; legal true or false
}

/// P2/T5 target 7 — ROTATION-OPEN FAILURE PATH: make the wal dir read-only (chmod
/// 0500) AFTER part 1 passes cap/2 (timing-tolerant: the cap is the 1 MiB floor,
/// the stream needs ~245 records to rotate, the chmod lands ~125 records early).
/// The next rotation's open fails → the WalStream goes dead → every further record
/// is refused (W4: keeps its seq, never counted) → the session fails at close-out:
/// the engine is reaped (run_session reaps BEFORE the WAL error surfaces), the
/// supervisor writes a terminal status and exits fatal. The WAL keeps part 1
/// COMPLETE (line-terminated, seq contiguous from 1) and NO part 2 is ever created
/// (the failed open mints nothing).
#[test]
fn rotation_open_failure_midrun_is_fatal_and_keeps_part1() {
    let tmp = TempDir::new("rotfail");
    let state = tmp.path().join("state");
    let bridge = "sup-rotfail";
    const CAP: u64 = 1 << 20;
    // 400 lines × ~4.3 KiB ≈ 1.7 MiB: part 1 rotates at ~record 245; 5 ms cadence.
    let script = "pad=$(head -c 4000 /dev/zero | tr '\\0' 'x'); i=0; while [ $i -lt 400 ]; do echo \"$pad\"; sleep 0.005; i=$((i+1)); done";
    let b = drill_bundle_cap(bridge, sh_args(&script), 300.0, (0.1, 1.0, 2.0, 3), 2.0, None, CAP);
    persist(&state, &b);

    let dir = state.join("bridges").join(bridge);
    let wal_dir = dir.join("wal");
    let log = tmp.path().join("rotfail.stderr");
    let mut sup = ChildGuard::new(spawn_supervisor(&state, bridge, &log));
    let engine_pid = wait_ready(&state, bridge, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("supervisor never became ready; stderr: {}", stderr_text(&log)));

    // timing-tolerant trigger: chmod the moment part 1 crosses cap/2 — still ~125
    // records (~0.7 s) short of the rotation that must then fail.
    assert!(
        wait_until(Duration::from_secs(20), || wal_parts(&wal_dir)
            .first()
            .is_some_and(|(_, _, s, _)| *s >= CAP / 2)),
        "part 1 never crossed cap/2; stderr: {}",
        stderr_text(&log)
    );
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wal_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let _restore = WalDirWritableGuard(wal_dir.clone()); // RAII: writable again on any exit

    // the engine runs to its bound; the session then fails at close-out (the first
    // WAL error wins) — the supervisor must exit FATAL with a terminal status.
    let sup_exit = sup
        .wait(Duration::from_secs(30))
        .expect("supervisor never exited after the rotation failure");
    assert_eq!(
        sup_exit.code(),
        Some(1),
        "the session must fail fatal (EXIT_FATAL=1): {sup_exit:?}; stderr: {}",
        stderr_text(&log)
    );
    let status = read_status(&state, bridge).expect("status.json must survive the fatal path");
    assert_eq!(
        status["state"],
        serde_json::json!("stopped"),
        "the terminal status must not leave ready/running standing: {status}"
    );
    assert!(
        status["detail"]
            .as_str()
            .is_some_and(|d| d.contains("WAL persistence failed")),
        "the terminal detail must name the WAL failure: {status}"
    );
    assert!(
        !dir.join("engine.pid").exists(),
        "the fatal path must clear engine.pid (the engine is reaped before the WAL error surfaces)"
    );
    assert!(proc_gone(engine_pid), "the engine must be gone (reaped before the WAL error surfaces)");

    // the WAL: part 1 ONLY, complete and contiguous — the failed rotation minted
    // no part 2, and every record after the dead stream was refused (W4).
    let parts = wal_parts(&wal_dir);
    assert_eq!(parts.len(), 1, "the failed rotation must create no part 2: {parts:?}");
    let (no, _path, size, bytes) = &parts[0];
    assert_eq!(*no, 1);
    assert!(
        *size <= CAP + 8192,
        "part 1 must respect the cap + one-line slack: {size}"
    );
    assert_eq!(
        bytes.last(),
        Some(&b'\n'),
        "part 1 must stay complete (the record that crossed the cap stays in it)"
    );
    let run_ids = lem_bridge::wal::runs(&state, bridge);
    assert_eq!(run_ids.len(), 1, "{run_ids:?}");
    let recs = lem_bridge::wal::WalReader::open(&state, bridge, &run_ids[0])
        .expect("part 1 must open")
        .records()
        .expect("part 1 must replay cleanly");
    assert!(
        recs.len() < 400,
        "records after the dead stream must be refused (W4), got {} of 400",
        recs.len()
    );
    assert!(
        recs.len() >= 150,
        "part 1 must hold a full cap's worth of records before the failure, got {}",
        recs.len()
    );
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(r.seq, i as u64 + 1, "seq contiguous from 1 at record {i}");
    }
}
