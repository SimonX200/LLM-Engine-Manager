//! §11 template render — integration tests moved verbatim out of `src/render.rs`'s inline
//! `mod tests` (T4c). They use only the public render surface + shared fixtures, so they live
//! in the crate's `tests/` directory (cargo-test harness `render`).

use lem_bridge::render::{parse_template, render_launch, render_launch_with_env, validate_template,
    Segment, TemplateContext};
use lem_bridge::test_fixtures::{negative_bundle, valid_bundle};
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn grammar_accept_table_renders_all_constructs_and_key_types() {
    let b = valid_bundle();
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(r.exe, "/bin/true");
    assert_eq!(r.cwd, "/tmp");
    assert_eq!(
        r.args,
        vec![
            "--serve",
            "4096",        // int cfg.context
            "--alpha",     // each params element 1 (in order)
            "--beta",      // each params element 2 (in order)
            "mode=hybrid", // embedded literal + enum cfg.mode
            "true",        // bool cfg.flag
            "2.5",         // float cfg.ratio
            "unit-label",  // string cfg.label
        ],
        "all five grammar constructs + int/bool/string/float/list(each)/enum must render"
    );
    assert_eq!(r.env_file, Some(String::new()), "{{ cfg.env_file }} renders \"\"");
    assert_eq!(
        r.env_refs,
        BTreeMap::from([
            ("TEST_ENV".to_string(), "true".to_string()),
            ("TEST_RATIO".to_string(), "1.5".to_string()),
            ("TEST_NAME".to_string(), "n".to_string()),
        ]),
        "env_refs carry desired.env values AS WRITTEN (no resolution here — T3)"
    );
    assert_eq!(
        r.args.len(),
        8,
        "each expansion must yield separate argv entries, not one joined string"
    );
    // expected_rendered in the fixture matches the rendered result (argv/json references)
    assert_eq!(b.expected_rendered["args"], json!(r.args));
}

#[test]
fn whitespace_inside_braces_is_flexible_and_literals_embed_mid_token() {
    let b = negative_bundle(|b| {
        b.launch.exe = "{{cfg.exe}}".into();
        b.launch.args = vec![
            "--ctx={{cfg.context}}".into(),
            "{{  cfg.context  }}".into(),
            "{{cfg.mode}}".into(),
            "plain literal".into(),
        ];
        b.launch.cwd = "  {{ cfg.cwd }}  ".into();
        b.launch.env_file = None;
        b.launch.user = None;
    });
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(r.exe, "/bin/true");
    assert_eq!(r.cwd, "  /tmp  ", "surrounding literal text is kept verbatim");
    assert_eq!(
        r.args,
        vec!["--ctx=4096", "4096", "hybrid", "plain literal"],
        "{{cfg.x}} and padded {{  cfg.x  }} both parse; literals can carry embedded expressions"
    );
}

/// G1 (review): grammar table — adjacent templates concatenate; whitespace INSIDE the
/// braces is PINNED (leading/trailing tab/newline tolerated via trim; whitespace that
/// SPLITS the expression into tokens is rejected); unicode literals and unicode cfg values
/// render verbatim; `{{ each params }}` is rejected in exe AND cwd (LaunchText), not only
/// env_file.
#[test]
fn grammar_table_adjacent_concat_unicode_and_each_context_pins() {
    // adjacent templates in ONE arg produce plain concatenation (no separator inserted)
    let b = negative_bundle(|b| {
        b.launch.args = vec!["{{cfg.label}}{{cfg.mode}}".into(), "a{{ cfg.ratio }}b".into()];
    });
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(
        r.args,
        vec!["unit-labelhybrid".to_string(), "a2.5b".to_string()],
        "adjacent templates concatenate verbatim"
    );

    // PINNED behavior: whitespace (incl. tab/newline) immediately INSIDE the braces is
    // trimmed by parse_expr — `{{\tcfg.mode\n}}` and `{{ cfg.mode\t}}` both render.
    let b2 = negative_bundle(|b| {
        b.launch.args = vec!["{{\tcfg.mode\n}}".into(), "{{ cfg.mode\t}}".into()];
    });
    let r2 = render_launch_with_env(&b2, |_| None).unwrap();
    assert_eq!(r2.args, vec!["hybrid".to_string(), "hybrid".to_string()]);

    // …but whitespace that SPLITS the expression into tokens (`cfg` / `.mode`) is NOT
    // tolerated: multi-token non-`each` expressions are parse.unsupported_construct.
    let b3 = negative_bundle(|b| {
        b.launch.args = vec!["{{ cfg\n.mode }}".into()];
    });
    let err = render_launch_with_env(&b3, |_| None).unwrap_err();
    assert_eq!(err.code(), "parse.unsupported_construct", "{err}");

    // unicode literals AND unicode cfg values render verbatim (no escaping, no mangling)
    let b4 = negative_bundle(|b| {
        b.desired["label"] = json!("ünïcödé-値→✓");
        b.launch.args = vec!["→{{cfg.label}}←".into()];
    });
    let r4 = render_launch_with_env(&b4, |_| None).unwrap();
    assert_eq!(
        r4.args,
        vec!["→ünïcödé-値→✓←".to_string()],
        "unicode literals + unicode cfg values render verbatim"
    );

    // `{{ each params }}` is rejected in exe AND cwd (LaunchText context) with
    // launch.each_only_in_args — not only in env_file
    let exe_each = negative_bundle(|b| b.launch.exe = "{{ each params }}".into());
    let err = render_launch_with_env(&exe_each, |_| None).unwrap_err();
    assert_eq!(err.code(), "launch.each_only_in_args", "{err}");
    let cwd_each = negative_bundle(|b| b.launch.cwd = "{{ each params }}".into());
    let err = render_launch_with_env(&cwd_each, |_| None).unwrap_err();
    assert_eq!(err.code(), "launch.each_only_in_args", "{err}");
}

#[test]
fn each_expansion_preserves_order_and_is_only_for_standalone_argv_elements() {
    let b = negative_bundle(|b| {
        b.desired["params"] = json!(["--third", "--first", "--second", "--fourth"]);
        b.launch.args = vec![
            "--head".into(),
            "{{ each params }}".into(),
            "{{each params}}".into(),
            "--tail".into(),
        ];
    });
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(
        r.args,
        vec![
            "--head", "--third", "--first", "--second", "--fourth", "--third", "--first",
            "--second", "--fourth", "--tail"
        ],
        "each expands in source-list order; two each elements each expand to separate argv rows"
    );
    let empty = negative_bundle(|b| {
        b.desired["params"] = json!([]);
        b.launch.args = vec!["{{ each params }}".into(), "after".into()];
    });
    assert_eq!(render_launch_with_env(&empty, |_| None).unwrap().args, vec!["after"]);
}

#[test]
fn cfg_lookup_uses_desired_schema_default_and_config_sections() {
    // desired missing -> schema default (context default 2048 per fixture schema)
    let b = negative_bundle(|b| {
        let map = b.desired.as_object_mut().unwrap();
        map.remove("context");
        b.launch.args = vec!["{{ cfg.context }}".into()];
    });
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(r.args, vec!["2048"], "schema default fills a missing cfg lookup");

    // schema name '--max-context' normalized to key max_context / max-context
    let schema_named = negative_bundle(|b| {
        b.schema = json!({"args": [{"name": "--max-context", "type": "int", "default": 131072}]});
        b.desired = json!({"exe": "/bin/true", "cwd": "/", "args": ["{{cfg.max_context}}"]});
        b.launch.exe = "{{ cfg.exe }}".into();
        b.launch.cwd = "{{ cfg.cwd }}".into();
        b.launch.args = vec!["{{ cfg.max_context }}".into()];
        b.launch.env_file = None;
        b.launch.user = None;
    });
    let r = render_launch_with_env(&schema_named, |_| None).unwrap();
    assert_eq!(r.args, vec!["131072"], "dash flag schema default matched via normalized key");

    // desired config map lookup (desired.args.<key>), desired.config.<key>, flat dotted path
    let b2 = negative_bundle(|b| {
        let map = b.desired.as_object_mut().unwrap();
        map.remove("label");
        map.insert("args".into(), json!({"label": "from-args-map"}));
        map.remove("context");
        map.insert("config".into(), json!({"context": 777}));
        map.insert("nested".into(), json!({"deep": {"leaf": "dot-value"}}));
        b.launch.args = vec![
            "{{ cfg.label }}".into(),
            "{{ cfg.context }}".into(),
            "{{ cfg.nested.deep.leaf }}".into(),
        ];
    });
    let r = render_launch_with_env(&b2, |_| None).unwrap();
    assert_eq!(
        r.args,
        vec!["from-args-map", "777", "dot-value"],
        "cfg lookups resolve desired config sections and dotted paths"
    );
}

#[test]
fn env_lookup_reads_process_environment() {
    let key = "LEM_T2_PROCESS_ENV_LOOKUP_9E7B";
    std::env::set_var(key, "process-env-value");
    let b = negative_bundle(|b| {
        b.launch.args = vec![format!("{{{{ env.{key} }}}}")];
    });
    let r = render_launch(&b).unwrap();
    std::env::remove_var(key);
    assert_eq!(r.args, vec!["process-env-value"]);
}

#[test]
fn request_scoped_forms_are_rejected_in_launch_context_with_clear_errors() {
    let rv = render_launch_with_env(
        &negative_bundle(|b| b.launch.args = vec!["{{ value }}".into()]),
        |_| None,
    );
    let err = rv.unwrap_err();
    assert_eq!(err.code(), "launch.request_scoped_value");
    assert!(
        err.to_string().contains("request-scoped") && err.to_string().contains("{{ value }}"),
        "clear request-scoped message: {err}"
    );

    let rq = render_launch_with_env(
        &negative_bundle(|b| b.launch.args = vec!["{{ req.max_new }}".into()]),
        |_| None,
    );
    let err = rq.unwrap_err();
    assert_eq!(err.code(), "launch.request_scoped_req");
    assert!(
        err.to_string().contains("request-scoped") && err.to_string().contains("P2 has no request delivery"),
        "clear request-scoped/P2 message: {err}"
    );
    // request context accepts both (parse-time grammar is shared, launch context rejects them)
    let parsed = parse_template("GEN {{ value }} {{ req.max_new }}", TemplateContext::Request)
        .unwrap();
    assert!(
        parsed.segments.contains(&Segment::Value)
            && parsed.segments.contains(&Segment::Req("max_new".into()))
    );
}

#[test]
fn illegal_grammar_forms_are_rejected_at_parse_time_with_distinct_codes() {
    let cases: Vec<(&str, TemplateContext, &str)> = vec![
        ("{{ for x in params }}", TemplateContext::LaunchArg, "parse.loop"),
        ("{{#each params}}", TemplateContext::LaunchArg, "parse.loop"),
        ("{{ if cfg.flag }}", TemplateContext::LaunchArg, "parse.conditional"),
        ("{{#if cfg.flag}}", TemplateContext::LaunchArg, "parse.conditional"),
        ("{{ cfg.label | upper }}", TemplateContext::LaunchArg, "parse.filter"),
        ("{{ cfg.context + 1 }}", TemplateContext::LaunchArg, "parse.arithmetic"),
        ("{{ cfg.label() }}", TemplateContext::LaunchArg, "parse.function_call"),
        ("{{ fn(cfg.label) }}", TemplateContext::LaunchArg, "parse.function_call"),
        ("{{ cfg.{{ label }} }}", TemplateContext::LaunchArg, "parse.nested_braces"),
        ("{{ foo.bar }}", TemplateContext::LaunchArg, "parse.unknown_namespace"),
        ("{{ cfg.label", TemplateContext::LaunchArg, "parse.dangling_open"),
        ("abc }}", TemplateContext::LaunchArg, "parse.dangling_close"),
        ("{{ cfg.1bad }}", TemplateContext::LaunchArg, "parse.invalid_key"),
        ("{{ cfg. }}", TemplateContext::LaunchArg, "parse.invalid_key"),
        ("{{   }}", TemplateContext::LaunchArg, "parse.empty_expr"),
        ("{{ 1 + 2 }}", TemplateContext::LaunchArg, "parse.arithmetic"),
        ("{{ cfg.label foo }}", TemplateContext::LaunchArg, "parse.unsupported_construct"),
        // G1: `each` with extra tokens is an unsupported construct in ANY context —
        // including non-args (LaunchText), where it is refused at parse before the
        // context gate ever sees it.
        ("{{ each params extra }}", TemplateContext::LaunchText, "parse.unsupported_construct"),
        ("{{ each a b }}", TemplateContext::LaunchArg, "parse.unsupported_construct"),
        ("--x={{ each params }}", TemplateContext::LaunchArg, "launch.each_not_standalone"),
        ("{{ each params }}", TemplateContext::LaunchText, "launch.each_only_in_args"),
        ("{{ each }}", TemplateContext::LaunchText, "parse.invalid_key"),
    ];
    let mut distinct_codes = std::collections::BTreeSet::new();
    for (tpl, ctx, want_code) in cases {
        let err = parse_template(tpl, ctx).expect_err(&format!("must reject {tpl:?}"));
        assert_eq!(
            err.code(),
            want_code,
            "template {tpl:?} in {ctx:?}: wrong code (message: {err})"
        );
        distinct_codes.insert(err.code());
    }
    for expected in [
        "parse.loop",
        "parse.conditional",
        "parse.filter",
        "parse.arithmetic",
        "parse.function_call",
        "parse.nested_braces",
        "parse.unknown_namespace",
        "parse.dangling_open",
        "parse.dangling_close",
        "parse.invalid_key",
        "parse.empty_expr",
        "parse.unsupported_construct",
        "launch.each_not_standalone",
        "launch.each_only_in_args",
    ] {
        assert!(
            distinct_codes.contains(expected),
            "missing distinct illegal-form code {expected}: {distinct_codes:?}"
        );
    }
    // validate_template is the parser-only legality entry validate.rs uses
    assert!(validate_template("{{ foo.bar }}", TemplateContext::LaunchArg).is_err());
    assert!(validate_template("{{ cfg.label }}", TemplateContext::LaunchArg).is_ok());
}

#[test]
fn render_missing_cfg_key_reports_dotted_path_and_missing_env_reports_name() {
    let missing = render_launch_with_env(
        &negative_bundle(|b| b.launch.args = vec!["{{ cfg.missing.deep.key }}".into()]),
        |_| None,
    )
    .unwrap_err();
    assert_eq!(missing.code(), "render.missing_key");
    assert_eq!(missing.path().as_deref(), Some("cfg.missing.deep.key"));
    assert!(missing.to_string().contains("cfg.missing.deep.key"), "{missing}");

    let absent_name = "LEM_T2_ENV_SURELY_ABSENT_MARK";
    assert!(std::env::var(absent_name).is_err());
    let missing_env = render_launch_with_env(
        &negative_bundle(|b| b.launch.args = vec![format!("{{{{ env.{absent_name} }}}}")]),
        |_| None,
    )
    .unwrap_err();
    assert_eq!(missing_env.code(), "render.missing_env");
    assert_eq!(missing_env.path().as_deref(), Some(format!("env.{absent_name}").as_str()));
    assert!(missing_env.to_string().contains(absent_name));
}

#[test]
fn each_requires_a_list_and_scalar_contexts_reject_lists() {
    let wrong_type = render_launch_with_env(
        &negative_bundle(|b| {
            b.desired["params"] = json!("not-a-list");
            b.launch.args = vec!["{{ each params }}".into()];
        }),
        |_| None,
    )
    .unwrap_err();
    assert_eq!(wrong_type.code(), "render.each_not_list");
    assert_eq!(wrong_type.path().as_deref(), Some("cfg.params"));
    assert!(wrong_type.to_string().contains("requires a list value, got string"), "{wrong_type}");

    let int_type = render_launch_with_env(
        &negative_bundle(|b| {
            b.desired["params"] = json!(42);
            b.launch.args = vec!["{{ each params }}".into()];
        }),
        |_| None,
    )
    .unwrap_err();
    assert_eq!(int_type.code(), "render.each_not_list");
    assert!(int_type.to_string().contains("got number"), "{int_type}");

    let scalar_list = render_launch_with_env(
        &negative_bundle(|b| {
            b.desired["params"] = json!(["--a", "--b"]);
            b.launch.args = vec!["{{ cfg.params }}".into()];
        }),
        |_| None,
    )
    .unwrap_err();
    assert_eq!(scalar_list.code(), "render.type_mismatch");
    assert_eq!(scalar_list.path().as_deref(), Some("cfg.params"));
    assert!(scalar_list.to_string().contains("requires a scalar value, got list"), "{scalar_list}");

    let missing_each = render_launch_with_env(
        &negative_bundle(|b| b.launch.args = vec!["{{ each nope }}".into()]),
        |_| None,
    )
    .unwrap_err();
    assert_eq!(missing_each.code(), "render.missing_key");
    assert_eq!(missing_each.path().as_deref(), Some("each.nope"));
}

#[test]
fn env_refs_stay_as_written_including_secret_and_env_file_references() {
    let b = negative_bundle(|b| {
        b.desired["env"] = json!({
            "API_KEY": "secret:unit_key",
            "CONFIG": "env_file:/etc/unit.env",
            "PLAIN": "plain-value",
        });
        b.launch.env_file = Some("{{ cfg.env_file }}".into());
    });
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(
        r.env_refs,
        BTreeMap::from([
            ("API_KEY".to_string(), "secret:unit_key".to_string()),
            ("CONFIG".to_string(), "env_file:/etc/unit.env".to_string()),
            ("PLAIN".to_string(), "plain-value".to_string()),
        ]),
        "references stay AS WRITTEN; resolution is T3"
    );
}

#[test]
fn literal_only_templates_and_no_env_file_render_without_lookups() {
    let b = negative_bundle(|b| {
        b.launch.exe = "/bin/sh".into();
        b.launch.args = vec!["-c".into(), "echo hello".into()];
        b.launch.cwd = "/".into();
        b.launch.env_file = None;
        b.launch.user = None;
        b.desired = json!({"bridge": "unit-bridge", "env": {}});
        b.schema = json!({});
    });
    let r = render_launch_with_env(&b, |_| None).unwrap();
    assert_eq!(r.exe, "/bin/sh");
    assert_eq!(r.args, vec!["-c", "echo hello"]);
    assert_eq!(r.cwd, "/");
    assert_eq!(r.env_file, None);
    assert!(r.env_refs.is_empty());
}

#[test]
fn env_secretish_key_refused_and_value_never_read() {
    // round-2 CRITICAL-4: the M9 guard had NO test (mutation-deleting-it survived).
    // Pin: refusal happens BEFORE the lookup, so the process value is never even read.
    use std::sync::atomic::{AtomicUsize, Ordering};
    for key in ["API_TOKEN", "LEM_TOKEN", "AWS_ACCESS_KEY", "DB_PASSWORD", "SERVICE_CREDENTIAL"] {
        let reads = AtomicUsize::new(0);
        let b = negative_bundle(|b| b.launch.args = vec![format!("--x={{{{ env.{key} }}}}").into()]);
        let res = render_launch_with_env(&b, |k| {
            let _ = k;
            reads.fetch_add(1, Ordering::SeqCst);
            Some("SHOULD-NEVER-BE-READ".to_string())
        });
        let e = res.unwrap_err();
        assert_eq!(e.code(), "render.env_key_forbidden", "{key}: {e}");
        assert_eq!(reads.load(Ordering::SeqCst), 0, "{key}: value was read before refusal");
    }
    // documented cost of the blunt heuristic: a legit-looking key containing KEY is also
    // refused (allowlist model is P5) — pinned so the trade-off cannot regress silently.
    let b = negative_bundle(|b| b.launch.args = vec!["{{ env.TOKENIZER_PATH }}".into()]);
    assert_eq!(
        render_launch_with_env(&b, |_| Some("/x".into())).unwrap_err().code(),
        "render.env_key_forbidden"
    );
}

/// T4 hardening (mutation-gap closure): the M9 secretish-env-key guard
/// (`is_secretish_env_key`) upper-cases BEFORE the marker match — pin that it cannot be
/// bypassed by case (the round-2 CRITICAL-4 test only covered UPPER-case keys), including
/// the refusal-before-lookup property, and the trade-off in reverse: a lower-case
/// NON-secretish key still renders (the guard is marker-based, not a blanket ban).
#[test]
fn forbidden_env_key_guard_is_case_insensitive() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for key in ["api_token", "Api_Token", "service_credential", "dB_PASSWORD"] {
        let reads = AtomicUsize::new(0);
        let b = negative_bundle(|b| b.launch.args = vec![format!("--x={{{{ env.{key} }}}}").into()]);
        let e = render_launch_with_env(&b, |k| {
            let _ = k;
            reads.fetch_add(1, Ordering::SeqCst);
            Some("SHOULD-NEVER-BE-READ".to_string())
        })
        .unwrap_err();
        assert_eq!(e.code(), "render.env_key_forbidden", "{key}: {e}");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "{key}: the value was read before refusal"
        );
    }
    // a lower-case NON-secretish key renders (no blanket ban)
    let b = negative_bundle(|b| b.launch.args = vec!["--x={{ env.log_level }}".into()]);
    let r = render_launch_with_env(&b, |_| Some("info".into())).unwrap();
    assert!(
        r.args.iter().any(|a| a == "--x=info"),
        "log_level must render: {:?}",
        r.args
    );
}
