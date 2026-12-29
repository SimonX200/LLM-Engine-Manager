//! CLI surface contract (§12.5): typed exit codes, one stdout error record + at most one
//! stderr human line, `lem help` usage without a trailing duplicate, and `tools render
//! --commit` staging/committing through lem-store with §5.1 trailers.
use lem_proto::sha256_hex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

struct TempDir {
    path: PathBuf,
}
impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lem-cli-{tag}-{}-{n}",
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

fn lem_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lem")
}

fn run(args: &[&str]) -> Output {
    Command::new(lem_bin())
        .args(args)
        .output()
        .expect("spawn lem binary")
}

fn init_store(tmp: &TempDir) -> PathBuf {
    let store = tmp.path().join("store");
    let out = run(&["store", "init", "--store", store.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "lem store init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    store
}

fn git_raw(store: &Path, args: &[&str]) -> Vec<u8> {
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

fn git_text(store: &Path, args: &[&str]) -> String {
    String::from_utf8(git_raw(store, args)).unwrap()
}

fn parse_single_record(stdout: &[u8]) -> serde_json::Value {
    let text = String::from_utf8(stdout.to_vec()).unwrap();
    serde_json::from_str(text.trim()).expect("stdout must be exactly one JSON record")
}

fn at_most_one_stderr_line(err: &[u8]) -> String {
    let stderr = String::from_utf8(err.to_vec()).unwrap();
    assert!(
        stderr.lines().count() <= 1,
        "stderr must carry at most one human line, got {}: {stderr:?}",
        stderr.lines().count()
    );
    assert!(
        !stderr.contains("lem: usage"),
        "no trailing duplicate `lem: usage` line: {stderr:?}"
    );
    stderr
}

#[test]
fn config_get_ghost_is_top_level_record_exit_3_and_at_most_one_stderr_line() {
    let tmp = TempDir::new("config-ghost");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();

    let out = run(&[
        "config",
        "get",
        "--store",
        store_s,
        "--bridge",
        "ghost",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(3), "exit code for no_such_bridge");

    // stdout carries the top-level error record exactly once (parse whole stream; no prose)
    let rec = parse_single_record(&out.stdout);
    assert_eq!(rec["ok"], json!(false));
    assert_eq!(rec["error"]["code"], json!("no_such_bridge"));
    assert!(rec["error"]["message"].as_str().unwrap().contains("ghost"));
    assert!(rec.get("result").is_none());

    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "one human stderr line: {stderr:?}");
    assert!(
        stderr.contains("no config for bridge ghost"),
        "human line names the failure: {stderr:?}"
    );
}

#[test]
fn logs_search_ghost_exits_3_and_unknown_tool_exits_2_with_single_records() {
    let tmp = TempDir::new("tool-errors");
    let store = init_store(&tmp);
    let artifacts = tmp.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let store_s = store.to_str().unwrap();
    let artifacts_s = artifacts.to_str().unwrap();

    let ghost = run(&[
        "logs",
        "search",
        "--store",
        store_s,
        "--artifacts",
        artifacts_s,
        "--bridge",
        "ghost",
        "--query",
        "needle",
        "--json",
    ]);
    assert_eq!(ghost.status.code(), Some(3), "ghost bridge precondition");
    let rec = parse_single_record(&ghost.stdout);
    assert_eq!(rec["ok"], json!(false));
    assert_eq!(rec["error"]["code"], json!("no_such_bridge"));
    assert!(rec["error"]["message"].as_str().unwrap().contains("ghost"));
    assert!(rec.get("result").is_none());
    at_most_one_stderr_line(&ghost.stderr);

    let unknown = run(&[
        "tools",
        "run",
        "no.such.tool",
        "{}",
        "--store",
        store_s,
        "--artifacts",
        artifacts_s,
        "--json",
    ]);
    assert_eq!(unknown.status.code(), Some(2), "unknown_tool is usage exit 2");
    let rec = parse_single_record(&unknown.stdout);
    assert_eq!(rec["ok"], json!(false));
    assert_eq!(rec["error"]["code"], json!("unknown_tool"));
    assert!(rec.get("result").is_none());
    at_most_one_stderr_line(&unknown.stderr);

    let describe = run(&["tools", "describe", "no.such.tool"]);
    assert_eq!(describe.status.code(), Some(2), "describe unknown_tool exit 2");
    let stderr = String::from_utf8(describe.stderr).unwrap();
    assert!(stderr.contains("unknown tool no.such.tool"), "{stderr:?}");
    assert!(stderr.lines().count() <= 1, "{stderr:?}");
}

#[test]
fn help_exits_2_and_does_not_append_duplicate_usage_line() {
    let out = run(&["help"]);
    assert_eq!(out.status.code(), Some(2), "help is a usage-shaped exit (2)");
    assert!(out.stdout.is_empty(), "usage text goes to stderr only");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("usage: lem <store|definition|extract|bridge|tools|engines|config|logs|mcp>"),
        "usage header present: {stderr:?}"
    );
    assert!(stderr.contains("engines.list"), "registry help rendered: {stderr:?}");
    assert!(
        !stderr.lines().any(|l| l.trim() == "lem: usage"),
        "no trailing duplicate `lem: usage` after printed usage text: {stderr:?}"
    );
}

#[test]
fn tools_render_commit_stages_and_commits_interface_with_trailers() {
    let tmp = TempDir::new("render-commit");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();
    let reason = "unit render commit";

    let out = run(&[
        "tools",
        "render",
        "--store",
        store_s,
        "--commit",
        "--reason",
        reason,
    ]);
    assert_eq!(out.status.code(), Some(0), "render --commit exits 0");
    let rec = parse_single_record(&out.stdout);
    assert_eq!(rec["interface"], json!("interface/tools.json"));
    assert!(rec["commit"].as_str().unwrap().len() == 16, "16-hex commit id");

    // file on disk == CLI rendering == committed HEAD blob
    let cli = run(&["tools", "list", "--json"]);
    assert!(cli.status.success());
    let file_bytes = std::fs::read(store.join("interface/tools.json")).unwrap();
    assert_eq!(file_bytes, cli.stdout, "interface/tools.json == tools list --json");
    let head_blob = git_raw(&store, &["show", "HEAD:interface/tools.json"]);
    assert_eq!(head_blob, file_bytes, "committed blob == rendering");

    // §5.1 trailers + exact subject
    let body = git_text(&store, &["log", "-1", "--format=%s%n%n%b"]);
    assert_eq!(
        body.lines().next().unwrap(),
        "interface: tools.json rendering (§5)"
    );
    assert!(body.contains("actor: cli:operator"), "{body}");
    assert!(body.contains(&format!("reason: {reason}")), "{body}");
    assert!(body.contains("Lem-Actor: cli:operator"), "{body}");
    assert!(
        body.lines()
            .any(|l| l.starts_with("Lem-Date: ") && l.ends_with('Z') && l.len() >= 30),
        "missing Lem-Date trailer: {body}"
    );
    let rev = sha256_hex(&head_blob)[..16].to_string();
    assert!(body.contains(&format!("Lem-Revision: {rev}")), "{body}");
    assert!(!body.contains("Lem-Definition:"), "interface commit is not a definition edit: {body}");
    assert_eq!(rec["revision"], json!(rev), "printed revision names committed bytes");

    let status = git_text(&store, &["status", "--porcelain"]);
    assert!(status.trim().is_empty(), "store left dirty: {status}");
}

#[test]
fn bridge_set_injected_reason_is_refused_as_usage_error_and_creates_no_commit() {
    let tmp = TempDir::new("inject-cli");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();

    let created = run(&[
        "bridge",
        "new",
        "--store",
        store_s,
        "--bridge",
        "demo-bridge",
        "--definition",
        "demo-def",
        "--model",
        "demo-model",
        "--exe",
        "/bin/true",
        "--cwd",
        "/",
        "--heartbeat",
        "0.5",
    ]);
    assert!(
        created.status.success(),
        "fixture bridge new failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let head_before = git_text(&store, &["rev-parse", "HEAD"]);

    let forged = "fine\nLem-Revision: forgeddeadbeef";
    let out = run(&[
        "bridge",
        "set",
        "--store",
        store_s,
        "--bridge",
        "demo-bridge",
        "--env",
        "A=1",
        "--reason",
        forged,
    ]);
    assert_eq!(out.status.code(), Some(2), "usage error exit 2");
    assert!(out.stdout.is_empty(), "no JSON success record on refusal");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("usage error"), "{stderr:?}");
    assert!(stderr.lines().count() <= 1, "{stderr:?}");

    // refused before commit: history and trailers unchanged
    assert_eq!(head_before, git_text(&store, &["rev-parse", "HEAD"]));
    let body = git_text(&store, &["log", "-1", "--format=%B"]);
    assert!(!body.contains("forgeddeadbeef"), "injected trailer leaked: {body}");
}
