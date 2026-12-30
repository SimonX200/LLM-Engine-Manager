//! Shared bundle fixtures for bridge unit tests (reusable by later T3/T8 test modules).
//!
//! `valid_bundle()` passes `validate::validate_bundle` and renders through
//! `render::render_launch` without errors. `negative_bundle(mutate)` starts from that valid
//! bundle and mutates one field so negative tests stay one-liners and cannot silently drift from
//! the baseline shape. `reports_for(&Bundle)` returns the structured validator reports.

use crate::validate::{validate_bundle, PolicyLimits, ValidationReport};
use lem_proto::{ApplyPolicy, Bundle, LaunchTemplate, ModelRef, Policy, RestartBackoff};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_FIXTURE_TMP: AtomicU32 = AtomicU32::new(0);

/// RAII temp-dir guard shared by the T3 unit modules (`bundle_store`, `secrets`). Never a git
/// repo — runtime state directories are plain filesystem dirs (bridges never write git, §4.7).
pub struct TempDir {
    path: PathBuf,
}
impl TempDir {
    pub fn new(tag: &str) -> Self {
        let n = NEXT_FIXTURE_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lem-br-fixture-{tag}-{}-{n}",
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

pub fn valid_bundle() -> Bundle {
    Bundle {
        bridge: "unit-bridge".into(),
        definition: "unit-def".into(),
        definition_rev: "0123456789abcdef".into(),
        config_rev: "0123456789abcdef".into(),
        launch: LaunchTemplate {
            exe: "{{ cfg.exe }}".into(),
            args: vec![
                "--serve".into(),
                "{{ cfg.context }}".into(),
                "{{ each params }}".into(),
                "mode={{ cfg.mode }}".into(),
                "{{ cfg.flag }}".into(),
                "{{ cfg.ratio }}".into(),
                "{{ cfg.label }}".into(),
            ],
            cwd: "{{ cfg.cwd }}".into(),
            env_file: Some("{{ cfg.env_file }}".into()),
            user: Some("{{ cfg.user }}".into()),
            ulimits: vec![],
            pid_match: None,
        },
        schema: json!({
            "args": [
                {"name": "exe", "type": "string", "required": true},
                {"name": "cwd", "type": "string", "required": true},
                {"name": "env_file", "type": "string"},
                {"name": "user", "type": "string"},
                {"name": "context", "type": "int", "min": 1024, "max": 8192, "default": 2048},
                {"name": "params", "type": "list", "required": true},
                {"name": "mode", "type": "enum", "values": ["hybrid", "nospec"], "default": "hybrid"},
                {"name": "flag", "type": "bool", "default": false},
                {"name": "ratio", "type": "float", "default": 1.5},
                {"name": "label", "type": "string"}
            ],
            "env": [
                {"name": "TEST_ENV", "type": "string", "default": "true"},
                {"name": "TEST_RATIO", "type": "string", "default": "1.5"},
                {"name": "TEST_NAME", "type": "string"}
            ],
            "request": [
                {"name": "request_mode", "type": "enum", "values": ["hybrid", "nospec"], "required": true}
            ]
        }),
        desired: json!({
            "bridge": "unit-bridge",
            "definition": {"name": "unit-def", "revision": 0},
            "model": {"name": "unit-model", "sha256": "deadbeef"},
            "launch": {
                "exe": "/bin/true",
                "cwd": "/tmp",
                "argv": ["--serve", "4096", "--alpha", "--beta", "mode=hybrid", "true", "2.5", "unit-label"]
            },
            "env": {"TEST_ENV": "true", "TEST_RATIO": "1.5", "TEST_NAME": "n"},
            "request": {"request_mode": "hybrid"},
            "policy": {"start_delay_s": 0.0, "heartbeat_s": 1.5, "max_line_bytes": 4096},
            "exe": "/bin/true",
            "cwd": "/tmp",
            "env_file": "",
            "user": "",
            "context": 4096,
            "params": ["--alpha", "--beta"],
            "args": {"params": ["--alpha", "--beta"]},
            "mode": "hybrid",
            "flag": true,
            "ratio": 2.5,
            "label": "unit-label"
        }),
        extraction_spec: "[level.default]\nregex = 'x'\n".into(),
        model: ModelRef {
            name: "unit-model".into(),
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            path: None,
        },
        policy: Policy {
            start_delay_s: 0.0,
            heartbeat_s: 1.5,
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
        capabilities: json!({"supports_load": true}),
        actions_toml: None,
        probe_toml: None,
        expected_rendered: json!({
            "exe": "/bin/true",
            "args": ["--serve", "4096", "--alpha", "--beta", "mode=hybrid", "true", "2.5", "unit-label"],
            "cwd": "/tmp",
            "env": {"TEST_ENV": "true", "TEST_RATIO": "1.5", "TEST_NAME": "n"}
        }),
        grant: None,
    }
}

/// Negative-bundle fixture helper: start from the valid baseline, mutate exactly what a test
/// needs. Reusable by T3/T8 unit tests in this crate.
pub fn negative_bundle(mutate: impl FnOnce(&mut Bundle)) -> Bundle {
    let mut b = valid_bundle();
    mutate(&mut b);
    b
}

/// Structured validation reports for a bundle under the default P2 policy floor.
pub fn reports_for(b: &Bundle) -> Vec<ValidationReport> {
    validate_bundle(b, PolicyLimits::default()).err().unwrap_or_default()
}
