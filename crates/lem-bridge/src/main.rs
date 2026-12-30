//! lem-bridge — the per-engine bridge binary (§19.2). COMPOSITION ROOT ONLY: parse argv,
//! validate the bridge name, dispatch into `lem_bridge::supervisor`. No lifecycle logic
//! lives here — the same rule the server/node composition roots follow (AGENTS.md, §4.6).
//!
//! The `lem` CLI's `bridge run` stays an in-process one-shot (`lem_bridge::run_bridge`) —
//! the split is deliberate until T8's transport push delivers bundles to the bridge process
//! itself (§19.2 crate-manifest note). This binary's `run --once` is its own one-shot door;
//! `run` (no `--once`) is the supervised lifecycle.

use lem_bridge::supervisor::{self, RunArgs};
use lem_proto::validate_bridge_name;
use std::path::PathBuf;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(dispatch(&argv));
}

fn opt(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1))
        .cloned()
}

fn usage() -> i32 {
    eprintln!("usage: lem-bridge run --state <dir> --bridge <name> [--secrets <dir>] [--once]");
    eprintln!("       lem-bridge status --state <dir> --bridge <name>");
    eprintln!("       lem-bridge stop --state <dir> --bridge <name>");
    supervisor::EXIT_USAGE
}

/// T4 review: reject unknown flags instead of silently ignoring them — every token after the
/// command must be a known flag (or the value of one). A typo'd `--stat`/`--bride` used to
/// fall through to "missing --state" or, worse, run with a default the operator never chose.
fn unknown_flag(cmd: &str, argv: &[String]) -> Option<String> {
    let value_flags: &[&str] = if cmd == "run" {
        &["--state", "--bridge", "--secrets"]
    } else {
        &["--state", "--bridge"]
    };
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        if a == "--once" && cmd == "run" {
            i += 1; // flag without value
            continue;
        }
        if value_flags.contains(&a) {
            i += 2; // flag + its value token (a trailing value-less flag falls out of the
                     // loop; `opt()` then reports the missing value as a usage error)
            continue;
        }
        return Some(argv[i].clone());
    }
    None
}

fn dispatch(argv: &[String]) -> i32 {
    let Some(cmd) = argv.first() else {
        return usage();
    };
    if !matches!(cmd.as_str(), "run" | "status" | "stop") {
        eprintln!("lem-bridge: unknown command {cmd}");
        return usage();
    }
    if let Some(f) = unknown_flag(cmd, argv) {
        eprintln!("lem-bridge: unknown flag {f} for command {cmd}");
        return usage();
    }
    let Some(state) = opt(argv, "--state") else {
        eprintln!("lem-bridge: missing --state");
        return usage();
    };
    let Some(bridge) = opt(argv, "--bridge") else {
        eprintln!("lem-bridge: missing --bridge");
        return usage();
    };
    if let Err(why) = validate_bridge_name(&bridge) {
        eprintln!("lem-bridge: bad bridge name {bridge}: {why}");
        return supervisor::EXIT_USAGE;
    }
    let state_root = PathBuf::from(state);
    match cmd.as_str() {
        "run" => {
            // same secrets-dir default as the CLI's `bridge run` (<state>/secrets). The
            // CANDIDATE path is passed through; the supervisor re-checks existence on every
            // prepare attempt, so a secret dropped in AFTER boot still ends the §4.4 wait
            // (the CLI's one-shot collapses existence once — same effective behaviour).
            let secrets = opt(argv, "--secrets")
                .map(PathBuf::from)
                .unwrap_or_else(|| state_root.join("secrets"));
            supervisor::run(&RunArgs {
                state_root,
                bridge,
                secrets_dir: Some(secrets),
                once: argv.iter().any(|a| a == "--once"),
            })
        }
        "status" => supervisor::status(&state_root, &bridge),
        "stop" => supervisor::stop(&state_root, &bridge),
        _ => usage(),
    }
}