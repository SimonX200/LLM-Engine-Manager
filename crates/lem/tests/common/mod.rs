//! Shared CLI test harness helpers — extracted from the former `tests/cli.rs` monolith
//! (T4c domain split). Every `cli_*` test binary declares `mod common;` and reuses these
//! through `use common::*;`. `#![allow(dead_code)]` because each binary only uses a subset.
//! Bodies are verbatim from `cli.rs`; only visibility (`pub`) was added for cross-binary use.
#![allow(dead_code)]

pub use serde_json::json;
pub use std::path::{Path, PathBuf};
pub use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

pub struct TempDir {
    path: PathBuf,
}
impl TempDir {
    pub fn new(tag: &str) -> Self {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lem-cli-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn lem_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lem")
}

pub fn run(args: &[&str]) -> Output {
    Command::new(lem_bin())
        .args(args)
        .output()
        .expect("spawn lem binary")
}

pub fn init_store(tmp: &TempDir) -> PathBuf {
    let store = tmp.path().join("store");
    let out = run(&["store", "init", "--store", store.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "lem store init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    store
}

pub fn git_raw(store: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .arg("-C")
        .arg(store)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

pub fn git_text(store: &Path, args: &[&str]) -> String {
    String::from_utf8(git_raw(store, args)).unwrap()
}

pub fn parse_single_record(stdout: &[u8]) -> serde_json::Value {
    let text = String::from_utf8(stdout.to_vec()).unwrap();
    serde_json::from_str(text.trim()).expect("stdout must be exactly one JSON record")
}

pub fn at_most_one_stderr_line(err: &[u8]) -> String {
    let stderr = String::from_utf8(err.to_vec()).unwrap();
    assert!(
        stderr.lines().count() <= 1,
        "stderr must carry at most one human line, got {}: {stderr:?}",
        stderr.lines().count()
    );
    assert!(
        !stderr.lines().any(|l| l.trim() == "lem: usage"),
        "no trailing duplicate `lem: usage` line: {stderr:?}"
    );
    stderr
}

pub fn lem_date_trailer(body: &str) -> &str {
    let ts = body
        .lines()
        .find_map(|l| l.strip_prefix("Lem-Date: "))
        .unwrap_or_else(|| panic!("missing Lem-Date trailer: {body}"));
    assert_eq!(ts.len(), 24, "Lem-Date must be YYYY-MM-DDTHH:MM:SS.mmmZ: {ts:?}");
    let b = ts.as_bytes();
    assert_eq!(
        [b[4], b[7], b[10], b[13], b[16], b[19], b[23]],
        [b'-', b'-', b'T', b':', b':', b'.', b'Z'],
        "Lem-Date separators: {ts:?}"
    );
    for r in [0..4, 5..7, 8..10, 11..13, 14..16, 17..19, 20..23] {
        assert!(
            ts[r.clone()].bytes().all(|c| c.is_ascii_digit()),
            "Lem-Date non-digit at {r:?}: {ts:?}"
        );
    }
    let m: u32 = ts[5..7].parse().unwrap();
    let d: u32 = ts[8..10].parse().unwrap();
    let hh: u32 = ts[11..13].parse().unwrap();
    let mm: u32 = ts[14..16].parse().unwrap();
    let ss: u32 = ts[17..19].parse().unwrap();
    assert!(
        (1..=12).contains(&m)
            && (1..=31).contains(&d)
            && (0..=23).contains(&hh)
            && (0..=59).contains(&mm)
            && (0..=59).contains(&ss),
        "Lem-Date out-of-range fields: {ts:?}"
    );
    ts
}

pub fn assert_store_clean(store: &Path) {
    let status = git_text(store, &["status", "--porcelain"]);
    assert!(
        status.trim().is_empty(),
        "store must be clean after metadata rejection; git status --porcelain: {status:?}"
    );
}

pub fn config_desired_toml(store: &Path, bridge: &str) -> String {
    let out = run(&[
        "config",
        "get",
        "--store",
        store.to_str().unwrap(),
        "--bridge",
        bridge,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "config get {bridge} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rec = parse_single_record(&out.stdout);
    rec["desired_toml"]
        .as_str()
        .unwrap_or_else(|| panic!("config get result missing desired_toml: {rec}"))
        .to_string()
}

pub fn write_definition_source(dir: &Path, name_toml_escaped: &str, extract: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("definition.toml"),
        format!("[id]\nname = \"{name_toml_escaped}\"\nversion = 1\n"),
    )
    .unwrap();
    std::fs::write(dir.join("extract.toml"), extract).unwrap();
}

pub fn sha256sum_digest(tmp: &TempDir, tag: &str, bytes: &[u8]) -> String {
    let path = tmp.path().join(format!("sha256sum-{tag}.bin"));
    std::fs::write(&path, bytes).unwrap();
    let out = Command::new("sha256sum")
        .arg(&path)
        .output()
        .expect("spawn sha256sum");
    assert!(
        out.status.success(),
        "sha256sum failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let hex = text.split_whitespace().next().expect("sha256sum digest").to_string();
    assert_eq!(hex.len(), 64, "sha256sum digest length: {hex}");
    assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "sha256sum digest hex: {hex}");
    hex
}

pub fn sha256sum_16(tmp: &TempDir, tag: &str, bytes: &[u8]) -> String {
    sha256sum_digest(tmp, tag, bytes)[..16].to_string()
}

pub fn run_owned(args: &[String]) -> Output {
    Command::new(lem_bin())
        .args(args)
        .output()
        .expect("spawn lem binary")
}

pub fn seed_demo_store(tmp: &TempDir) -> (PathBuf, String) {
    let store = init_store(tmp);
    let store_s = store.to_str().unwrap().to_string();
    let def_src = tmp.path().join("demo-def-src");
    std::fs::create_dir_all(&def_src).unwrap();
    std::fs::write(
        def_src.join("definition.toml"),
        "[id]\nname = \"demo-def\"\nversion = 1\n\n[capabilities]\nsupports_load = true\n\n\
         [[schema.env]]\nname = \"API_KEY\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"ENV_FILE_REF\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"PLAIN\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"S\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"E\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"L\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"UNIT_KEEPALIVE\"\ntype = \"string\"\n",
    )
    .unwrap();
    std::fs::write(def_src.join("extract.toml"), "[level.default]\nregex = 'x'\n").unwrap();
    let seed = run(&[
        "definition",
        "commit",
        "--store",
        &store_s,
        "--from",
        def_src.to_str().unwrap(),
        "--reason",
        "seed definition",
    ]);
    assert!(
        seed.status.success(),
        "seed definition failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    (store, store_s)
}

pub fn cli_new_sh_bridge(
    store_s: &str,
    bridge: &str,
    script: &str,
    envs: &[(&str, &str)],
) -> Output {
    let mut args: Vec<String> = vec![
        "bridge".into(),
        "new".into(),
        "--store".into(),
        store_s.into(),
        "--bridge".into(),
        bridge.into(),
        "--definition".into(),
        "demo-def".into(),
        "--model".into(),
        "none".into(),
        "--exe".into(),
        "/bin/sh".into(),
        "--cwd".into(),
        "/".into(),
        "--heartbeat".into(),
        "3.0".into(),
        "--argv".into(),
        "-c".into(),
        "--argv".into(),
        script.into(),
    ];
    for (k, v) in envs {
        args.push("--env".into());
        args.push(format!("{k}={v}"));
    }
    run_owned(&args)
}

pub fn cli_push_bridge(store_s: &str, state_s: &str, bridge: &str) -> Output {
    run(&[
        "bridge",
        "push",
        "--store",
        store_s,
        "--state",
        state_s,
        "--bridge",
        bridge,
    ])
}

pub fn cli_run_bridge(state_s: &str, bridge: &str) -> Output {
    run(&[
        "bridge",
        "run",
        "--state",
        state_s,
        "--bridge",
        bridge,
    ])
}

pub fn write_mode_file(path: &Path, content: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

pub fn state_files_containing_excluding(dir: &Path, needle: &str, skip: &Path) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let skip_abs = skip.to_path_buf();
    while let Some(d) = stack.pop() {
        if d == skip_abs {
            continue;
        }
        let rd = std::fs::read_dir(&d).unwrap_or_else(|e| panic!("read_dir {d:?}: {e}"));
        for entry in rd {
            let entry = entry.unwrap_or_else(|e| panic!("read_dir entry in {d:?}: {e}"));
            let p = entry.path();
            if p == skip_abs {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("read {p:?}: {e}"));
                if String::from_utf8_lossy(&bytes).contains(needle) {
                    hits.push(p);
                }
            }
        }
    }
    hits
}
