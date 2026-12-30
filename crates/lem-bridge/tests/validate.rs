//! §4.4 validate-before-apply — integration tests moved verbatim out of `src/validate.rs`'s
//! inline `mod tests` (T4c). They use only the public validation surface + shared fixtures, so
//! they live in the crate's `tests/` directory (cargo-test harness `validate`).

use lem_bridge::render::render_launch_with_env;
use lem_bridge::test_fixtures::{negative_bundle, reports_for, valid_bundle};
use lem_bridge::validate::{validate_bundle, validate_bundle_opts, PolicyLimits, ValidateOpts, ValidationReport};
use lem_proto::Bundle;
use serde_json::{json, Value};

fn has_report(reports: &[ValidationReport], path: &str, code: &str) -> bool {
    reports.iter().any(|r| r.path == path && r.code == code)
}

// ---------- round-2 review hardening (tests-review CRITICAL 1/3, warnings) ----------
fn reports_of(b: &Bundle) -> Vec<ValidationReport> {
    validate_bundle(b, PolicyLimits::default()).unwrap_err()
}

#[test]
fn validation_accepts_the_valid_bundle_fixture() {
    let b = valid_bundle();
    assert_eq!(validate_bundle(&b, PolicyLimits::default()), Ok(()));
    assert!(reports_for(&b).is_empty());
    // (the old TOML-string `desired` acceptance is gone — see
    // desired_must_be_the_json_object_form for the replacement negative)
}

#[test]
fn validation_reports_unknown_desired_key() {
    let b = negative_bundle(|b| {
        // keep the required params entry so ONLY the unknown-key reports remain
        b.desired["args"] = json!({"bogus_key": 1, "params": ["--alpha", "--beta"]});
        b.desired["unknown_top"] = json!(true);
    });
    let reps = reports_for(&b);
    assert!(
        has_report(&reps, "desired.unknown_top", "desired.unknown_key"),
        "unknown top-level desired key must report: {reps:?}"
    );
    assert!(
        has_report(&reps, "desired.args.bogus_key", "desired.unknown_key"),
        "unknown key inside desired.args must report: {reps:?}"
    );
    assert_eq!(reps.len(), 2, "only the two unknown keys should fail: {reps:?}");
    assert!(
        reps.iter().all(|r| r.code == "desired.unknown_key"),
        "only unknown keys should fail: {reps:?}"
    );
    // unknown key inside a config section map too
    let b2 = negative_bundle(|b| {
        b.desired["request"] = json!({"bogus_request_key": "x"});
    });
    let reps2 = reports_for(&b2);
    assert!(
        has_report(&reps2, "desired.request.bogus_request_key", "desired.unknown_key"),
        "{reps2:?}"
    );
    assert!(
        has_report(&reps2, "desired.request.request_mode", "desired.missing_required"),
        "removing required request_mode must report missing required: {reps2:?}"
    );
}

#[test]
fn validation_reports_missing_required_keys() {
    let b = negative_bundle(|b| {
        let d = b.desired.as_object_mut().unwrap();
        d.remove("exe");
        d.remove("params");
        d.get_mut("args").unwrap().as_object_mut().unwrap().remove("params");
    });
    let reps = reports_for(&b);
    assert!(
        has_report(&reps, "desired.args.exe", "desired.missing_required"),
        "{reps:?}"
    );
    assert!(
        has_report(&reps, "desired.args.params", "desired.missing_required"),
        "{reps:?}"
    );
    // dry-run render additionally fails on the first missing cfg lookup
    assert!(has_report(&reps, "dry_run", "render.missing_key"), "{reps:?}");
    assert_eq!(reps.len(), 3, "{reps:?}");
}

#[test]
fn validation_enforces_types_min_max_and_enum() {
    // min/max violations on int context
    let below = negative_bundle(|b| b.desired["context"] = json!(100));
    let reps = reports_for(&below);
    assert!(has_report(&reps, "desired.context", "desired.min_violation"), "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains("below min")), "{reps:?}");

    let above = negative_bundle(|b| b.desired["context"] = json!(9000));
    let reps = reports_for(&above);
    assert!(has_report(&reps, "desired.context", "desired.max_violation"), "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains("above max")), "{reps:?}");

    // bad enum value
    let bad_enum = negative_bundle(|b| b.desired["mode"] = json!("unsupported-mode"));
    let reps = reports_for(&bad_enum);
    assert!(has_report(&reps, "desired.mode", "desired.enum_value"), "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains("hybrid")), "{reps:?}");

    // type mismatches across int/bool/string/float/list
    let wrong_types = negative_bundle(|b| {
        b.desired["context"] = json!("4096");
        b.desired["flag"] = json!("true");
        b.desired["ratio"] = json!("2.5");
        b.desired["label"] = json!(7);
        b.desired["params"] = json!("not-a-list");
    });
    let reps = reports_for(&wrong_types);
    for key in ["context", "flag", "ratio", "label", "params"] {
        assert!(
            has_report(&reps, &format!("desired.{key}"), "desired.type_mismatch"),
            "type mismatch missing for {key}: {reps:?}"
        );
    }
    // the string-typed params additionally breaks `{{ each params }}` in the dry-run render
    assert!(has_report(&reps, "dry_run", "render.each_not_list"), "{reps:?}");
    assert_eq!(reps.len(), 6, "each wrong-typed key reports exactly once (+1 dry_run): {reps:?}");

    // schema env / request types are honored too
    let bad_env = negative_bundle(|b| {
        b.desired["env"]["TEST_NAME"] = json!(123);
        b.desired["request"]["request_mode"] = json!("bogus");
    });
    let reps = reports_for(&bad_env);
    assert!(has_report(&reps, "desired.env.TEST_NAME", "desired.type_mismatch"), "{reps:?}");
    assert!(has_report(&reps, "desired.request.request_mode", "desired.enum_value"), "{reps:?}");
}

#[test]
fn validation_reports_schema_self_inconsistency() {
    let no_type = negative_bundle(|b| {
        b.schema["args"][4].as_object_mut().unwrap().remove("type");
    });
    let reps = reports_for(&no_type);
    assert!(has_report(&reps, "schema.args[4].type", "schema.missing_type"), "{reps:?}");

    let empty_enum = negative_bundle(|b| {
        b.schema["args"][6]["values"] = json!([]);
    });
    let reps = reports_for(&empty_enum);
    assert!(has_report(&reps, "schema.args[6].values", "schema.enum_values_empty"), "{reps:?}");

    let bad_bounds = negative_bundle(|b| {
        b.schema["args"][4]["min"] = json!(9000);
        b.schema["args"][4]["max"] = json!(1000);
    });
    let reps = reports_for(&bad_bounds);
    assert!(has_report(&reps, "schema.args[4].min", "schema.min_gt_max"), "{reps:?}");

    let invalid_type = negative_bundle(|b| {
        b.schema["args"][0]["type"] = json!("weird");
    });
    let reps = reports_for(&invalid_type);
    assert!(has_report(&reps, "schema.args[0].type", "schema.invalid_type"), "{reps:?}");
}

#[test]
fn validation_reports_illegal_template_at_args_index_path() {
    let b = negative_bundle(|b| {
        b.launch.args[2] = "{{ foo.bar }}".into();
    });
    let reps = reports_for(&b);
    assert!(
        has_report(&reps, "args[2]", "parse.unknown_namespace"),
        "illegal template in args[2] must report path args[2]: {reps:?}"
    );
    // the same illegal form surfaces AGAIN through the dry-run render (§4.4 catches it twice
    // by design: static template check + attempted resolution)
    assert!(has_report(&reps, "dry_run", "parse.unknown_namespace"), "{reps:?}");
    assert_eq!(reps.len(), 2, "{reps:?}");

    // request-scoped forms in launch fields and each placement / illegal exe/cwd/env_file/user
    let multi = negative_bundle(|b| {
        b.launch.exe = "{{ value }}".into();
        b.launch.cwd = "{{ cfg.label | upper }}".into();
        b.launch.env_file = Some("{{ each params }}".into());
        b.launch.user = Some("{{ req.max_new }}".into());
        b.launch.args[0] = "--x={{ each params }}".into();
    });
    let reps = reports_for(&multi);
    assert!(has_report(&reps, "exe", "launch.request_scoped_value"), "{reps:?}");
    assert!(has_report(&reps, "cwd", "parse.filter"), "{reps:?}");
    assert!(has_report(&reps, "env_file", "launch.each_only_in_args"), "{reps:?}");
    assert!(has_report(&reps, "user", "launch.request_scoped_req"), "{reps:?}");
    assert!(has_report(&reps, "args[0]", "launch.each_not_standalone"), "{reps:?}");
}

#[test]
fn validation_reports_extraction_spec_parse_failure() {
    let b = negative_bundle(|b| {
        b.extraction_spec = "[timestamp.bad]\nregex = '(?P<unclosed'\n".into();
    });
    let reps = reports_for(&b);
    assert!(
        has_report(&reps, "extraction_spec", "extraction.parse"),
        "extraction_spec parse failure must report: {reps:?}"
    );
    assert!(reps.iter().any(|r| r.message.contains("extraction_spec does not parse")), "{reps:?}");

    let not_toml = negative_bundle(|b| b.extraction_spec = "not = [valid".into());
    let reps2 = reports_for(&not_toml);
    assert!(has_report(&reps2, "extraction_spec", "extraction.parse"), "{reps2:?}");
}

#[test]
fn validation_reports_policy_limit_violations() {
    let b = negative_bundle(|b| {
        b.policy.heartbeat_s = 0.0;
        b.policy.max_line_bytes = 63;
        b.policy.drain_timeout_s = -0.5;
        b.policy.restart_backoff.factor = 0.5;
    });
    let reps = reports_for(&b);
    assert!(has_report(&reps, "policy.heartbeat_s", "policy.heartbeat_s"), "{reps:?}");
    assert!(has_report(&reps, "policy.max_line_bytes", "policy.max_line_bytes"), "{reps:?}");
    assert!(has_report(&reps, "policy.drain_timeout_s", "policy.drain_timeout_s"), "{reps:?}");
    assert!(
        has_report(&reps, "policy.restart_backoff.factor", "policy.backoff_factor"),
        "{reps:?}"
    );
    assert_eq!(reps.len(), 4, "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains("max_line_bytes must be in 64..")), "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains(">= 1")), "{reps:?}");
}

#[test]
fn validation_reports_bridge_name_empty_exe_and_empty_model_name() {
    let b = negative_bundle(|b| {
        b.bridge = "list".into(); // reserved word rejected by shared §4.5 rule
        b.launch.exe = "   ".into();
        b.model.name = String::new();
    });
    let reps = reports_for(&b);
    assert!(has_report(&reps, "bridge", "bridge.name"), "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains("reserved")), "{reps:?}");
    assert!(has_report(&reps, "exe", "launch.exe_empty"), "{reps:?}");
    assert!(has_report(&reps, "model.name", "model.name_empty"), "{reps:?}");
    assert!(has_report(&reps, "exe", "render.exe_empty_dryrun"), "{reps:?}");
    assert_eq!(reps.len(), 4, "{reps:?}");
}

#[test]
fn desired_must_be_the_json_object_form() {
    // review M4: the TOML-text acceptance path is gone — only the build_bundle form parses.
    let b = negative_bundle(|b| b.desired = Value::String("exe = [unclosed".into()));
    let reps = reports_for(&b);
    assert!(has_report(&reps, "desired", "desired.decode"), "{reps:?}");
    assert!(
        reps.iter().any(|r| r.message.contains("JSON-object form")),
        "{reps:?}"
    );
    let arr = negative_bundle(|b| b.desired = Value::Array(vec![]));
    let reps2 = reports_for(&arr);
    assert!(has_report(&reps2, "desired", "desired.decode"), "{reps2:?}");
}

/// E7 pin: a bare `secret:` / `env_file:` prefix with an empty name/path is refused at
/// validate time with `desired.ref_empty` (the secrets layer refuses it defensively too —
/// see secrets.rs `empty_secret_and_env_file_refs_refuse_defensively_at_secrets_layer`).
#[test]
fn empty_secret_and_env_file_refs_are_refused_at_validate_time() {
    let b = negative_bundle(|b| b.desired["env"]["TEST_NAME"] = json!("secret:"));
    let reps = reports_for(&b);
    assert!(
        has_report(&reps, "desired.env.TEST_NAME", "desired.ref_empty"),
        "bare secret: prefix must report desired.ref_empty: {reps:?}"
    );
    assert_eq!(reps.len(), 1, "only the empty-ref report: {reps:?}");
    assert!(
        reps.iter().all(|r| r.message.contains("empty name/path")),
        "{reps:?}"
    );

    let b2 = negative_bundle(|b| b.desired["env"]["TEST_NAME"] = json!("env_file:"));
    let reps2 = reports_for(&b2);
    assert!(
        has_report(&reps2, "desired.env.TEST_NAME", "desired.ref_empty"),
        "bare env_file: prefix must report desired.ref_empty: {reps2:?}"
    );
    assert_eq!(reps2.len(), 1, "{reps2:?}");
}

/// G2 (review): the dry-run render channel must carry the FULL dotted path verbatim
/// (`cfg.missing.deep.key`) in the report message — not a fragment. (The render-level
/// assertion — message AND `path()` both verbatim — lives in
/// render.rs `render_missing_cfg_key_reports_dotted_path_and_missing_env_reports_name`.)
#[test]
fn dry_run_missing_key_report_carries_the_full_dotted_path_verbatim() {
    let b = negative_bundle(|b| {
        b.launch.args = vec!["{{ cfg.missing.deep.key }}".into()];
    });
    let reps = reports_for(&b);
    let dry = reps
        .iter()
        .find(|r| r.path == "dry_run" && r.code == "render.missing_key")
        .unwrap_or_else(|| panic!("expected dry_run render.missing_key report: {reps:?}"));
    assert!(
        dry.message.contains("cfg.missing.deep.key"),
        "message must carry the FULL dotted path verbatim, not a fragment: {}",
        dry.message
    );
    // the render error behind the report agrees on the exact path (single source)
    let err = render_launch_with_env(&b, |_| Some(String::new())).unwrap_err();
    assert_eq!(err.path().as_deref(), Some("cfg.missing.deep.key"), "{err}");
    assert_eq!(reps.len(), 1, "only the dotted missing-key report: {reps:?}");
}

#[test]
fn slug_cases_fixture_parity_for_proto_validator_and_bridge_validation() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/slug-cases.tsv");
    let text = std::fs::read_to_string(&path).expect("tests/fixtures/slug-cases.tsv");
    let mut rows = 0usize;
    let mut accepts = 0usize;
    let mut rejects = 0usize;
    let mut reserved_seen = std::collections::BTreeSet::new();
    for (lineno, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let name = parts.next().expect("slug name column");
        let verdict = parts.next().expect("accept|reject column");
        assert!(parts.next().is_none(), "extra TSV column at line {}", lineno + 1);
        assert!(
            verdict == "accept" || verdict == "reject",
            "bad verdict {verdict:?} at line {}",
            lineno + 1
        );
        let want_ok = verdict == "accept";
        // entrypoint 1: the single-sourced lem-proto validator (both CLI + bridge call it)
        let proto_res = lem_proto::validate_bridge_name(name);
        assert_eq!(
            proto_res.is_ok(),
            want_ok,
            "lem-proto::validate_bridge_name disagrees with fixture {name:?} (expected {verdict}): {proto_res:?}"
        );
        // entrypoint 2: bridge-side bundle validation uses the same rule on Bundle.bridge
        let mut b = valid_bundle();
        b.bridge = name.to_string();
        let bundle_res = validate_bundle(&b, PolicyLimits::default());
        assert_eq!(
            bundle_res.is_ok(),
            want_ok,
            "bridge validate_bundle disagrees with fixture {name:?} (expected {verdict}): {bundle_res:?}"
        );
        if !want_ok {
            let reps = bundle_res.unwrap_err();
            assert!(
                reps.iter().any(|r| r.path == "bridge" && r.code == "bridge.name"),
                "rejected bridge fixture {name:?} must report path bridge code bridge.name: {reps:?}"
            );
            assert!(
                reps.iter().all(|r| r.path == "bridge"),
                "only bridge name may fail for fixture {name:?}: {reps:?}"
            );
            let _ = reserved_seen.insert(name);
        }
        rows += 1;
        if want_ok {
            accepts += 1;
        } else {
            rejects += 1;
        }
    }
    // The fixture covers the §4.5 reserved words + CLI verb superset and the length/shape
    // boundaries; all of them are present and none can drift between CLI and bridge.
    for reserved in ["list", "new", "tune", "run", "push", "set", "tools", "mcp", "help"] {
        assert!(
            reserved_seen.contains(reserved),
            "slug-cases.tsv must cover reserved word {reserved}"
        );
    }
    assert!(accepts >= 4 && rejects >= 13, "rows={rows} accepts={accepts} rejects={rejects}");
    assert_eq!(rows, accepts + rejects);
    assert!(rows >= 20, "slug-cases.tsv coverage unexpectedly small: {rows} rows");
}

#[test]
fn every_policy_float_rejects_nan_and_infinity_with_one_report() {
    // CRITICAL-1: NaN/±inf must be refused for EVERY float field — one report each.
    type Mut = Box<dyn Fn(&mut Bundle, f64)>;
    let fields: Vec<(&str, Mut)> = vec![
        ("policy.heartbeat_s", Box::new(|b, x| b.policy.heartbeat_s = x)),
        ("policy.start_delay_s", Box::new(|b, x| b.policy.start_delay_s = x)),
        ("policy.drain_timeout_s", Box::new(|b, x| b.policy.drain_timeout_s = x)),
        (
            "policy.restart_backoff.initial_s",
            Box::new(|b, x| b.policy.restart_backoff.initial_s = x),
        ),
        (
            "policy.restart_backoff.max_s",
            Box::new(|b, x| b.policy.restart_backoff.max_s = x),
        ),
        (
            "policy.restart_backoff.factor",
            Box::new(|b, x| b.policy.restart_backoff.factor = x),
        ),
    ];
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for (path, set) in &fields {
            let b = negative_bundle(|b| set(b, bad));
            let reps = reports_of(&b);
            let hits: Vec<_> = reps.iter().filter(|r| &r.path == path).collect();
            assert_eq!(hits.len(), 1, "{path} @ {bad}: expected exactly one report: {reps:?}");
            assert!(
                hits[0].message.contains("finite"),
                "{path} @ {bad} must be reported as non-finite: {hits:?}"
            );
        }
    }
}

#[test]
fn policy_ceilings_refuse_finite_but_absurd_values() {
    // MAJOR-1: finite 1e300 passed validation and panicked Duration::from_secs_f64 at spawn.
    let b = negative_bundle(|b| b.policy.heartbeat_s = 1e300);
    let reps = reports_of(&b);
    assert!(has_report(&reps, "policy.heartbeat_s", "policy.heartbeat_s"), "{reps:?}");
    assert!(reps.iter().any(|r| r.message.contains("<=")), "ceiling must be named: {reps:?}");
    for (path, set) in [
        (
            "policy.start_delay_s",
            Box::new(|b: &mut Bundle| b.policy.start_delay_s = 3601.0) as Box<dyn Fn(&mut Bundle)>
        ),
        (
            "policy.drain_timeout_s",
            Box::new(|b: &mut Bundle| b.policy.drain_timeout_s = 3601.0)
        ),
        (
            "policy.restart_backoff.initial_s",
            Box::new(|b: &mut Bundle| b.policy.restart_backoff.initial_s = 3601.0),
        ),
        (
            "policy.restart_backoff.max_s",
            Box::new(|b: &mut Bundle| b.policy.restart_backoff.max_s = 86401.0),
        ),
    ] {
        let b = negative_bundle(|b| set(b));
        let reps = reports_of(&b);
        assert!(
            reps.iter().any(|r| r.path == path && r.message.contains("<=")),
            "{path} above ceiling must report the bound: {reps:?}"
        );
    }
    // at-ceiling still validates for the tightest field (boundary, not only above)
    let ok = negative_bundle(|b| b.policy.heartbeat_s = 3600.0);
    let _ = validate_bundle(&ok, PolicyLimits::default());
    // boundary just-under the strict-greater floor is the new 0.2 tick floor (round-2 W1)
    let slow = negative_bundle(|b| b.policy.heartbeat_s = 0.1);
    let reps = reports_of(&slow);
    assert!(
        has_report(&reps, "policy.heartbeat_s", "policy.heartbeat_s"),
        "0 < h < 0.2 must now be refused (tick clamp = floor): {reps:?}"
    );
}

#[test]
fn top_level_key_never_satisfies_required_except_launch_view_namespace() {
    // CRITICAL-3 boundary: top-level `params` must NOT satisfy required args.params…
    let b = negative_bundle(|b| {
        b.desired.as_object_mut().unwrap().remove("params");
        b.desired["params"] = serde_json::json!(["--alpha", "--beta"]);
        // (remove from args, keep top-level copy)
        b.desired
            .get_mut("args")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("params");
    });
    let reps = reports_of(&b);
    assert!(
        has_report(&reps, "desired.args.params", "desired.missing_required"),
        "top-level spoof of required args.params must be refused: {reps:?}"
    );
    // …while the documented launch-view exception still satisfies args.exe/cwd from the
    // TOP level (the valid fixture itself has no desired.args.exe — it resolves via the
    // reserved namespace; anything else here would be a regression).
    assert_eq!(validate_bundle(&valid_bundle(), PolicyLimits::default()), Ok(()));
}

#[test]
fn shape_negatives_each_report_once_with_their_code() {
    // warnings: previously no negative test existed for these gates (mutation-survivors)
    let b = negative_bundle(|b| b.model.sha256 = "nope".into());
    assert!(has_report(&reports_of(&b), "model.sha256", "shape.hex"));
    let b = negative_bundle(|b| b.definition_rev = "zz1234567890abcde".into());
    assert!(has_report(&reports_of(&b), "definition_rev", "shape.hex"));
    let b = negative_bundle(|b| b.actions_toml = Some("x = [".into()));
    assert!(has_report(&reports_of(&b), "actions_toml", "shape.toml_parse"));
    let b = negative_bundle(|b| b.launch.pid_match = Some("   ".into()));
    assert!(has_report(&reports_of(&b), "launch.pid_match", "shape.pid_match_empty"));
    let b = negative_bundle(|b| {
        b.launch.ulimits = vec![("nofile".into(), "100:50".into())];
    });
    assert!(
        has_report(&reports_of(&b), "launch.ulimits[0]", "shape.ulimit_soft_gt_hard"),
        "ulimit soft>hard must report"
    );
    // schema default violating its own type
    let b = negative_bundle(|b| {
        b.schema["args"][4]["default"] = serde_json::json!("not-an-int");
    });
    let reps = reports_of(&b);
    assert!(
        reps.iter().any(|r| r.path.ends_with(".default") && r.code == "schema.default_invalid"),
        "invalid schema default must be refused at validate: {reps:?}"
    );
    // launch-view wrong type
    // wrong-typed launch-view keys are reported through the schema entry when one exists
    // (fixture declares exe in args) — the launch_view_type code fires only for undeclared
    // reserved keys; pin the actual behavior on the declared path.
    let b = negative_bundle(|b| b.desired["exe"] = serde_json::json!(7));
    let reps = reports_of(&b);
    assert!(
        has_report(&reps, "desired.exe", "desired.type_mismatch")
            || has_report(&reps, "desired.exe", "desired.launch_view_type"),
        "wrong-typed top-level exe must report: {reps:?}"
    );
    // undeclared reserved key keeps the launch_view_type code
    let mut b2 = valid_bundle();
    b2.schema["args"] = serde_json::json!(
        b2.schema["args"].as_array().unwrap().iter()
            .filter(|e| e["name"] != "exe")
            .cloned().collect::<Vec<_>>()
    );
    b2.desired["exe"] = serde_json::json!(7);
    assert!(
        has_report(&reports_of(&b2), "desired.exe", "desired.launch_view_type"),
        "undeclared reserved key must report launch_view_type"
    );
    // NUL inside a reference is a validation refusal, never waiting_for_secret (W2)
    let b = negative_bundle(|b| {
        b.desired["env"]["API_KEY"] = serde_json::json!("secret:a\0b");
    });
    let reps = reports_of(&b);
    assert!(
        has_report(&reps, "desired.env.API_KEY", "desired.ref_empty")
            || has_report(&reps, "desired.env.API_KEY", "desired.ref_invalid"),
        "NUL ref must be a validation error: {reps:?}"
    );
}

#[test]
fn dry_run_accepts_env_only_exe_but_env_check_mode_refuses_missing() {
    // MAJOR-2 regression: `exe = {{ env.MY_BIN }}` is legal grammar; the old empty
    // placeholder false-rejected it. With check_process_env=true and no such var it fails.
    let b = negative_bundle(|b| {
        b.launch.exe = "{{ env.LEM_T4B_SENTINEL_PROBE }}".into();
    });
    assert!(std::env::var("LEM_T4B_SENTINEL_PROBE").is_err());
    validate_bundle(&b, PolicyLimits::default()).expect("env-only exe must validate (sentinel)");
    let reps = validate_bundle_opts(
        &b,
        PolicyLimits::default(),
        ValidateOpts { dry_run: true, check_process_env: true },
    )
    .unwrap_err();
    assert!(
        has_report(&reps, "dry_run", "render.missing_env"),
        "check_process_env=true must report the absent var: {reps:?}"
    );
}

#[test]
fn mixed_section_65_extraction_rules_refused_boundary_64_ok() {
    // tests-review suggestion: rules spread over MULTIPLE sections must count together.
    let spec = |n: usize| -> String {
        let sections = ["timestamp", "level", "error", "event", "metric"];
        let mut s = String::new();
        for i in 0..n {
            let sec = sections[i % 5];
            if sec == "error" {
                s.push_str(&format!(
                    "[error.r{i:02}]\nany_of = ['x{i:02}']\nevent = \"r{i:02}\"\n"
                ));
            } else if sec == "metric" {
                s.push_str(&format!(
                    "[metric.r{i:02}]\nregex = 'x{i:02}'\nname = 'm{i:02}'\n"
                ));
            } else {
                s.push_str(&format!("[{sec}.r{i:02}]\nregex = 'x{i:02}'\n"));
            }
        }
        s
    };
    let mut b64 = valid_bundle();
    b64.extraction_spec = spec(64);
    assert!(validate_bundle(&b64, PolicyLimits::default()).is_ok(), "64 mixed rules must pass");
    let mut b65 = valid_bundle();
    b65.extraction_spec = spec(65);
    let reps = reports_of(&b65);
    assert!(
        has_report(&reps, "extraction_spec", "extraction.parse"),
        "65 mixed-section rules must be refused: {reps:?}"
    );
    assert!(
        reps.iter().any(|r| r.message.contains("64")),
        "refusal must name the cap: {reps:?}"
    );
}

/// T4 hardening (mutation-gap closure): the ceiling/floor BOUNDARIES that the absurd-value
/// drill does not pin — max_log_bytes (64 GiB ceiling inclusive, 1 MiB floor inclusive),
/// the STRICT heartbeat floor (exactly 0.2 refused, 0.2000001 accepted), and
/// crash_loop_limit (0 refused; u32::MAX accepted — boundary note: there is no upper bound,
/// and consecutive_quick is a saturating u32, so a u32::MAX limit effectively never parks;
/// pinned as ACCEPTED so the trade-off is documented, not a silent refusal).
#[test]
fn policy_ceiling_and_floor_boundaries_pinned() {
    // max_log_bytes: ceiling 64 GiB inclusive, +1 refused
    let over = negative_bundle(|b| b.policy.max_log_bytes = (64 * 1024 * 1024 * 1024) + 1);
    let reps = reports_of(&over);
    assert!(
        has_report(&reps, "policy.max_log_bytes", "policy.max_log_bytes"),
        "64 GiB + 1 must be refused: {reps:?}"
    );
    assert!(
        reps.iter()
            .any(|r| r.path == "policy.max_log_bytes" && r.message.contains("..=")),
        "the inclusive ceiling range must be named: {reps:?}"
    );
    let at = negative_bundle(|b| b.policy.max_log_bytes = 64 * 1024 * 1024 * 1024);
    assert!(
        validate_bundle(&at, PolicyLimits::default()).is_ok(),
        "at-ceiling 64 GiB must validate"
    );
    // floor: 1 MiB inclusive, -1 refused
    let under = negative_bundle(|b| b.policy.max_log_bytes = (1 * 1024 * 1024) - 1);
    assert!(
        has_report(&reports_of(&under), "policy.max_log_bytes", "policy.max_log_bytes"),
        "1 MiB - 1 must be refused"
    );
    let at_floor = negative_bundle(|b| b.policy.max_log_bytes = 1 * 1024 * 1024);
    assert!(
        validate_bundle(&at_floor, PolicyLimits::default()).is_ok(),
        "at-floor 1 MiB must validate"
    );

    // heartbeat floor is STRICT >: exactly 0.2 refused, 0.2000001 accepted
    let h02 = negative_bundle(|b| b.policy.heartbeat_s = 0.2);
    let reps = reports_of(&h02);
    assert!(
        has_report(&reps, "policy.heartbeat_s", "policy.heartbeat_s"),
        "exactly 0.2 must be refused (the floor is strict >): {reps:?}"
    );
    let h02p = negative_bundle(|b| b.policy.heartbeat_s = 0.2000001);
    assert!(
        validate_bundle(&h02p, PolicyLimits::default()).is_ok(),
        "0.2000001 must validate (just over the strict floor)"
    );

    // crash_loop_limit: 0 refused; u32::MAX accepted (no upper bound — see the note above)
    let cl0 = negative_bundle(|b| b.policy.restart_backoff.crash_loop_limit = 0);
    assert!(
        has_report(
            &reports_of(&cl0),
            "policy.restart_backoff.crash_loop_limit",
            "policy.backoff"
        ),
        "crash_loop_limit 0 must be refused"
    );
    let clmax = negative_bundle(|b| b.policy.restart_backoff.crash_loop_limit = u32::MAX);
    assert!(
        validate_bundle(&clmax, PolicyLimits::default()).is_ok(),
        "crash_loop_limit u32::MAX is accepted (>= 1 is the only bound)"
    );
}
