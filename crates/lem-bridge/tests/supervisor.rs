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
//! bundle refused at the boot gate.

use lem_proto::{ApplyPolicy, Bundle, LaunchTemplate, ModelRef, Policy, RestartBackoff};
use std::os::unix::fs::PermissionsExt;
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
/// the drill's timing; `pid_match` opts into adoption identity.
fn drill_bundle(
    bridge: &str,
    args: Vec<String>,
    heartbeat_s: f64,
    backoff: (f64, f64, f64, u32),
    drain_timeout_s: f64,
    pid_match: Option<&str>,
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
            max_log_bytes: 64 * 1024 * 1024,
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

/// `persist_bundle` pre-provisions the per-bridge `wal/` dir (bundle_store), so "no session
/// ran" means the dir holds no run files — not that the dir is absent.
fn wal_dir_is_empty(state: &Path, bridge: &str) -> bool {
    let dir = state.join("bridges").join(bridge).join("wal");
    match std::fs::read_dir(&dir) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => true,
    }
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

    std::thread::sleep(Duration::from_millis(900)); // ≈3+ retry cycles at min(heartbeat,2s)=0.25s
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
