//! exit codes / typed error records / rejected-metadata atomicity / trailers / BOM CLI drills — moved verbatim out of the former `tests/cli.rs` (T4c domain split). Helpers live in `tests/common/`.

mod common;
use common::*;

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

    // §12.5 fixes the typed exit rc and the JSON error record on stdout; the human stderr
    // line's wording/format is not contractual—only one non-empty line is allowed.
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert!(!stderr.trim().is_empty(), "one non-empty human stderr line: {stderr:?}");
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
    // §12.5 fixes rc + the JSON stdout error record; stderr carries at most one non-empty
    // human line and its wording/format is deliberately not pinned (content may vary).
    let ghost_stderr = at_most_one_stderr_line(&ghost.stderr);
    assert!(!ghost_stderr.trim().is_empty(), "one non-empty human stderr line: {ghost_stderr:?}");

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
    // §12.5 fixes rc + the JSON stdout error record; stderr carries at most one non-empty
    // human line and its wording/format is deliberately not pinned (content may vary).
    let unknown_stderr = at_most_one_stderr_line(&unknown.stderr);
    assert!(!unknown_stderr.trim().is_empty(), "one non-empty human stderr line: {unknown_stderr:?}");

    let describe = run(&["tools", "describe", "no.such.tool"]);
    assert_eq!(describe.status.code(), Some(2), "describe unknown_tool exit 2");
    assert!(describe.stdout.is_empty(), "describe errors go to stderr only");
    let stderr = String::from_utf8(describe.stderr).unwrap();
    assert!(stderr.contains("unknown tool no.such.tool"), "{stderr:?}");
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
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
fn tools_describe_matches_list_record_for_every_tool() {
    // U2: the unit side covers render_json() only; this binary test is the real coverage that
    // `lem tools describe <name>` renders the identical full ToolRecord as `lem tools list --json`
    // (all 8 fields, including input_schema + output_schema).
    let list = run(&["tools", "list", "--json"]);
    assert_eq!(list.status.code(), Some(0), "tools list --json exit 0");
    let arr = parse_single_record(&list.stdout);
    let records = arr.as_array().expect("tools list --json payload is an array");
    assert_eq!(records.len(), 3, "registry seed has 3 tools");
    assert_eq!(
        list.stdout,
        lem_registry::render_json().as_bytes(),
        "CLI rendering must equal registry render_json"
    );

    let expected_keys = [
        "cost_class",
        "description",
        "example",
        "input_schema",
        "mutating",
        "name",
        "output_schema",
        "requires_role",
    ];
    for listed in records {
        let obj = listed.as_object().expect("tool record object");
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, expected_keys.to_vec(), "every tool record carries all 8 fields: {listed}");
        let name = listed["name"].as_str().unwrap();
        let described = run(&["tools", "describe", name, "--json"]);
        assert_eq!(described.status.code(), Some(0), "tools describe {name} exit 0");
        assert!(described.stdout.ends_with(b"\n"), "describe stdout newline-terminated");
        let rec = parse_single_record(&described.stdout);
        assert_eq!(&rec, listed, "tools describe {name} differs from tools list --json record");
        assert_eq!(rec["input_schema"], listed["input_schema"]);
        assert_eq!(rec["output_schema"], listed["output_schema"]);
        assert!(rec.get("inputSchema").is_none(), "CLI describe must use input_schema: {rec}");
        assert!(described.stderr.is_empty(), "success describe must keep stderr empty: {:?}", described.stderr);
    }
}

#[test]
fn rejected_metadata_is_atomic_for_bridge_set_and_new() {
    let tmp = TempDir::new("bridge-atomic");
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
    ]);
    assert!(
        created.status.success(),
        "fixture bridge new failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let pre_config = config_desired_toml(&store, "demo-bridge");
    let head_before = git_text(&store, &["rev-parse", "--short=16", "HEAD"])
        .trim()
        .to_string();

    let forged_reason = "fine\nLem-Revision: forgeddeadbeef";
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
        forged_reason,
    ]);
    assert_eq!(out.status.code(), Some(2), "forged reason is usage exit 2");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "one usage line: {stderr:?}");
    assert!(stderr.starts_with("lem: ") && stderr.contains("usage error"), "{stderr:?}");
    assert_store_clean(&store);
    assert_eq!(
        config_desired_toml(&store, "demo-bridge"),
        pre_config,
        "config get must show pre-rejection desired.toml (no A=1 mutation absorbed)"
    );
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before,
        "rejected bridge set must create no commit"
    );

    let forged_actor = "tester\nLem-Actor: attacker";
    let out = run(&[
        "bridge",
        "set",
        "--store",
        store_s,
        "--bridge",
        "demo-bridge",
        "--env",
        "B=2",
        "--actor",
        forged_actor,
    ]);
    assert_eq!(out.status.code(), Some(2), "forged actor is usage exit 2");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "one usage line: {stderr:?}");
    assert!(stderr.contains("usage error"), "{stderr:?}");
    assert_store_clean(&store);
    assert_eq!(config_desired_toml(&store, "demo-bridge"), pre_config);
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before
    );

    let out = run(&[
        "bridge",
        "new",
        "--store",
        store_s,
        "--bridge",
        "demo-new-reason",
        "--definition",
        "demo-def",
        "--model",
        "demo-model",
        "--exe",
        "/bin/true",
        "--cwd",
        "/",
        "--reason",
        forged_reason,
    ]);
    assert_eq!(out.status.code(), Some(2), "bridge new forged reason exit 2");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(stderr.contains("usage error"), "{stderr:?}");
    assert_store_clean(&store);
    assert!(
        !store.join("bridges/demo-new-reason/desired.toml").exists(),
        "rejected bridge new must not leave desired.toml on disk"
    );
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before
    );

    let out = run(&[
        "bridge",
        "new",
        "--store",
        store_s,
        "--bridge",
        "demo-new-actor",
        "--definition",
        "demo-def",
        "--model",
        "demo-model",
        "--exe",
        "/bin/true",
        "--cwd",
        "/",
        "--actor",
        forged_actor,
    ]);
    assert_eq!(out.status.code(), Some(2), "bridge new forged actor exit 2");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(stderr.contains("usage error"), "{stderr:?}");
    assert_store_clean(&store);
    assert!(
        !store.join("bridges/demo-new-actor/desired.toml").exists(),
        "rejected bridge new must not leave desired.toml on disk"
    );
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before
    );
}

#[test]
fn rejected_metadata_and_name_are_atomic_for_definition_and_extract_mutations() {
    let tmp = TempDir::new("definition-atomic");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();
    let forged_reason = "fine\nLem-Revision: forgeddeadbeef";
    let forged_actor = "tester\nLem-Actor: attacker";

    // invalid [id].name from TOML (embedded newline) is rejected before writing
    let bad_src = tmp.path().join("bad-name-src");
    write_definition_source(&bad_src, "bad\\nname", "[level.default]\nregex = 'x'\n");
    let out = run(&[
        "definition",
        "commit",
        "--store",
        store_s,
        "--from",
        bad_src.to_str().unwrap(),
        "--reason",
        "fine",
    ]);
    assert_eq!(out.status.code(), Some(2), "bad definition name exit 2");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(
        stderr.contains("usage error") && stderr.contains("definition name"),
        "{stderr:?}"
    );
    assert_store_clean(&store);
    assert!(
        !store.join("definitions").exists(),
        "rejected definition name must not create definitions/<name>/ files"
    );

    let valid_src = tmp.path().join("valid-src");
    write_definition_source(&valid_src, "demo-def", "[level.default]\nregex = 'x'\n");

    for (flag, value, label) in [
        ("--reason", forged_reason, "reason"),
        ("--actor", forged_actor, "actor"),
    ] {
        let out = run(&[
            "definition",
            "commit",
            "--store",
            store_s,
            "--from",
            valid_src.to_str().unwrap(),
            flag,
            value,
        ]);
        assert_eq!(out.status.code(), Some(2), "definition commit forged {label} exit 2");
        let stderr = at_most_one_stderr_line(&out.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
        assert!(stderr.contains("usage error"), "{stderr:?}");
        assert_store_clean(&store);
        assert!(
            !store.join("definitions").exists(),
            "rejected definition commit forged {label} must not write definitions/ files"
        );
    }

    // seed a valid definition + a bridge referencing it so config get can be checked
    let seed = run(&[
        "definition",
        "commit",
        "--store",
        store_s,
        "--from",
        valid_src.to_str().unwrap(),
        "--reason",
        "seed definition",
    ]);
    assert!(
        seed.status.success(),
        "seed definition commit failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let created = run(&[
        "bridge",
        "new",
        "--store",
        store_s,
        "--bridge",
        "demo-ref",
        "--definition",
        "demo-def",
        "--model",
        "demo-model",
        "--exe",
        "/bin/true",
        "--cwd",
        "/",
    ]);
    assert!(
        created.status.success(),
        "bridge new failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let pre_config = config_desired_toml(&store, "demo-ref");
    let def_path = store.join("definitions/demo-def/definition.toml");
    let ext_path = store.join("definitions/demo-def/extract.toml");
    let def_before = std::fs::read(&def_path).unwrap();
    let ext_before = std::fs::read(&ext_path).unwrap();
    let head_before = git_text(&store, &["rev-parse", "--short=16", "HEAD"])
        .trim()
        .to_string();

    // rejected edit to an EXISTING definition must not bump its version or dirty store
    let out = run(&[
        "definition",
        "commit",
        "--store",
        store_s,
        "--from",
        valid_src.to_str().unwrap(),
        "--reason",
        forged_reason,
    ]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(stderr.contains("usage error"), "{stderr:?}");
    assert_store_clean(&store);
    assert_eq!(std::fs::read(&def_path).unwrap(), def_before, "definition.toml mutated");
    assert_eq!(std::fs::read(&ext_path).unwrap(), ext_before, "extract.toml mutated");
    assert_eq!(config_desired_toml(&store, "demo-ref"), pre_config);
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before
    );

    // extract append: forged reason, forged actor, forged --name
    for (flag, value, label) in [
        ("--reason", forged_reason, "reason"),
        ("--actor", forged_actor, "actor"),
    ] {
        let out = run(&[
            "extract",
            "append",
            "--store",
            store_s,
            "--name",
            "demo-def",
            "--block",
            "[level.extra]\nregex = 'y'",
            flag,
            value,
        ]);
        assert_eq!(out.status.code(), Some(2), "extract append forged {label} exit 2");
        let stderr = at_most_one_stderr_line(&out.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
        assert!(stderr.contains("usage error"), "{stderr:?}");
        assert_store_clean(&store);
        assert_eq!(std::fs::read(&def_path).unwrap(), def_before);
        assert_eq!(std::fs::read(&ext_path).unwrap(), ext_before);
        assert_eq!(config_desired_toml(&store, "demo-ref"), pre_config);
        assert_eq!(
            git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
            head_before
        );
    }

    let out = run(&[
        "extract",
        "append",
        "--store",
        store_s,
        "--name",
        "demo-def\nextra",
        "--block",
        "[level.bad]\nregex = 'z'",
        "--reason",
        "fine",
    ]);
    assert_eq!(out.status.code(), Some(2), "extract append forged name exit 2");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(
        stderr.contains("usage error") && stderr.contains("definition name"),
        "{stderr:?}"
    );
    assert_store_clean(&store);
    assert_eq!(std::fs::read(&def_path).unwrap(), def_before);
    assert_eq!(std::fs::read(&ext_path).unwrap(), ext_before);
    assert_eq!(config_desired_toml(&store, "demo-ref"), pre_config);
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before
    );
}

#[test]
fn rejected_metadata_is_atomic_for_tools_render_commit_and_online_run() {
    let tmp = TempDir::new("render-run-atomic");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();
    let forged_reason = "fine\nLem-Revision: forgeddeadbeef";
    let forged_actor = "tester\nLem-Actor: attacker";

    // tools render --commit must reject metadata before writing interface/tools.json
    for (flag, value, label) in [
        ("--reason", forged_reason, "reason"),
        ("--actor", forged_actor, "actor"),
    ] {
        let out = run(&[
            "tools",
            "render",
            "--store",
            store_s,
            "--commit",
            flag,
            value,
        ]);
        assert_eq!(out.status.code(), Some(2), "render --commit forged {label} exit 2");
        let stderr = at_most_one_stderr_line(&out.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
        assert!(stderr.contains("usage error"), "{stderr:?}");
        assert_store_clean(&store);
        assert!(
            !store.join("interface/tools.json").exists(),
            "rejected render --commit must not leave interface/tools.json on disk"
        );
    }

    // valid commit baseline, then rejected edit leaves bytes + HEAD unchanged
    let valid = run(&[
        "tools",
        "render",
        "--store",
        store_s,
        "--commit",
        "--reason",
        "baseline render",
    ]);
    assert!(
        valid.status.success(),
        "render --commit failed: {}",
        String::from_utf8_lossy(&valid.stderr)
    );
    let iface_path = store.join("interface/tools.json");
    let iface_before = std::fs::read(&iface_path).unwrap();
    let head_before = git_text(&store, &["rev-parse", "--short=16", "HEAD"])
        .trim()
        .to_string();
    let rejected = run(&[
        "tools",
        "render",
        "--store",
        store_s,
        "--commit",
        "--reason",
        forged_reason,
    ]);
    assert_eq!(rejected.status.code(), Some(2));
    assert_store_clean(&store);
    assert_eq!(std::fs::read(&iface_path).unwrap(), iface_before);
    assert_eq!(
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        head_before
    );

    // online run open/close commit path: rejected metadata must never append index/meta
    let def_src = tmp.path().join("run-def-src");
    write_definition_source(&def_src, "demo-def", "[level.default]\nregex = 'x'\n");
    let seed = run(&[
        "definition",
        "commit",
        "--store",
        store_s,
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
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/cr-progress.log");
    let fixture_s = fixture.to_str().unwrap();
    let created = run(&[
        "bridge",
        "new",
        "--store",
        store_s,
        "--bridge",
        "demo-run",
        "--definition",
        "demo-def",
        "--model",
        "demo-model",
        "--exe",
        "/bin/cat",
        "--cwd",
        "/",
        "--argv",
        fixture_s,
    ]);
    assert!(
        created.status.success(),
        "bridge new demo-run failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let state = tmp.path().join("state");
    let artifacts = tmp.path().join("artifacts");
    let pushed = run(&[
        "bridge",
        "push",
        "--store",
        store_s,
        "--state",
        state.to_str().unwrap(),
        "--bridge",
        "demo-run",
    ]);
    assert!(
        pushed.status.success(),
        "bridge push failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let run_head = git_text(&store, &["rev-parse", "--short=16", "HEAD"])
        .trim()
        .to_string();

    for (flag, value, label) in [
        ("--reason", forged_reason, "reason"),
        ("--actor", forged_actor, "actor"),
    ] {
        let out = run(&[
            "bridge",
            "run",
            "--store",
            store_s,
            "--state",
            state.to_str().unwrap(),
            "--artifacts",
            artifacts.to_str().unwrap(),
            "--bridge",
            "demo-run",
            "--online",
            flag,
            value,
        ]);
        assert_eq!(out.status.code(), Some(2), "online run forged {label} exit 2");
        let stderr = at_most_one_stderr_line(&out.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
        assert!(stderr.contains("usage error"), "{stderr:?}");
        assert_store_clean(&store);
        assert!(
            !store.join("bridges/demo-run/history/index.jsonl").exists(),
            "rejected online run must not append history/index.jsonl"
        );
        assert!(
            !store.join("bridges/demo-run/history/runs").exists(),
            "rejected online run must not write run meta.json"
        );
        assert_eq!(
            git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
            run_head
        );
    }
}

#[test]
fn tools_render_commit_with_out_is_bad_args_record_exit_2() {
    let tmp = TempDir::new("render-badargs");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();
    let out_path = tmp.path().join("render-out.json");
    let out = run(&[
        "tools",
        "render",
        "--store",
        store_s,
        "--commit",
        "--out",
        out_path.to_str().unwrap(),
        "--reason",
        "conflict",
    ]);
    assert_eq!(out.status.code(), Some(2), "--commit + --out is bad_args exit 2");
    let rec = parse_single_record(&out.stdout);
    assert_eq!(rec["ok"], json!(false));
    assert_eq!(rec["error"]["code"], json!("bad_args"));
    assert!(
        rec["error"]["message"].as_str().unwrap().contains("--commit"),
        "{rec}"
    );
    assert!(rec["error"]["hint"].as_str().is_some(), "{rec}");
    assert!(rec.get("result").is_none(), "{rec}");
    let stderr = at_most_one_stderr_line(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(stderr.contains("bad_args"), "{stderr:?}");
    assert_store_clean(&store);
    assert!(
        !store.join("interface/tools.json").exists(),
        "--commit + --out must not write interface/tools.json"
    );
    assert!(!out_path.exists(), "--commit + --out must not write --out either");
}

#[test]
fn cli_strips_utf8_bom_when_reading_user_config_files() {
    let tmp = TempDir::new("t4-bom-cli");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap().to_string();

    // definition source carrying a BOM in BOTH user files
    let def_src = tmp.path().join("bom-def-src");
    std::fs::create_dir_all(&def_src).unwrap();
    std::fs::write(
        def_src.join("definition.toml"),
        "\u{feff}[id]\nname = \"bom-def\"\nversion = 1\n\n\
         [[schema.env]]\nname = \"K\"\ntype = \"string\"\n\n\
         [[schema.env]]\nname = \"K2\"\ntype = \"string\"\n",
    )
    .unwrap();
    std::fs::write(
        def_src.join("extract.toml"),
        "\u{feff}[level.default]\nregex = 'x'\n",
    )
    .unwrap();
    let seed = run(&[
        "definition",
        "commit",
        "--store",
        &store_s,
        "--from",
        def_src.to_str().unwrap(),
        "--reason",
        "bom probe",
    ]);
    assert!(
        seed.status.success(),
        "BOM'd definition.toml/extract.toml must commit: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    // git carries the user's extract.toml bytes (BOM intact); definition.toml is re-serialized
    let ext_in_store = git_text(&store, &["show", "HEAD:definitions/bom-def/extract.toml"]);
    assert!(
        ext_in_store.starts_with('\u{feff}'),
        "raw commit keeps the user's BOM bytes: {ext_in_store:?}"
    );

    let state = tmp.path().join("state");
    let state_s = state.to_str().unwrap().to_string();
    let created = run(&[
        "bridge", "new",
        "--store", &store_s,
        "--bridge", "bom-probe",
        "--definition", "bom-def",
        "--model", "none",
        "--exe", "/bin/sh",
        "--cwd", "/",
        "--argv", "-c",
        "--argv", "true",
        "--env", "K=v",
        "--heartbeat", "3.0",
    ]);
    assert!(
        created.status.success(),
        "bridge new failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    // inject a BOM'd desired.toml (overwrite + raw git commit — the store is a plain git repo)
    let desired_rel = "bridges/bom-probe/desired.toml";
    let desired_path = store.join(desired_rel);
    let clean = std::fs::read(&desired_path).unwrap();
    let mut bommed = vec![0xef, 0xbb, 0xbf];
    bommed.extend_from_slice(&clean);
    std::fs::write(&desired_path, &bommed).unwrap();
    git_raw(&store, &["add", "-A"]);
    git_raw(&store, &["commit", "-m", "inject BOM'd desired.toml (test fixture)"]);

    // PUSH door: build_bundle must parse the BOM'd desired.toml and carry BOM-free spec text
    let pushed = cli_push_bridge(&store_s, &state_s, "bom-probe");
    assert!(
        pushed.status.success(),
        "push with BOM'd desired.toml/extract.toml failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let bundle: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state.join("bridges/bom-probe/bundle.json")).unwrap(),
    )
    .unwrap();
    let spec = bundle["extraction_spec"].as_str().unwrap();
    assert!(
        !spec.starts_with('\u{feff}'),
        "bundle extraction_spec must be BOM-free: {spec:?}"
    );
    assert!(spec.starts_with("[level.default]"), "{spec:?}");
    assert_eq!(bundle["desired"]["env"]["K"], serde_json::json!("v"));

    // config.get door (lem-registry): desired_toml comes back BOM-free
    let cfg = run(&["config", "get", "--store", &store_s, "--bridge", "bom-probe"]);
    assert!(
        cfg.status.success(),
        "config get failed: {}",
        String::from_utf8_lossy(&cfg.stderr)
    );
    let rec = parse_single_record(&cfg.stdout);
    let toml_text = rec["desired_toml"].as_str().unwrap();
    assert!(
        !toml_text.starts_with('\u{feff}'),
        "config.get desired_toml must be BOM-free: {toml_text:?}"
    );

    // bridge set door: parses the BOM'd desired.toml and rewrites it BOM-free
    let set = run(&[
        "bridge", "set",
        "--store", &store_s,
        "--bridge", "bom-probe",
        "--env", "K2=v2",
        "--reason", "bom probe set",
    ]);
    assert!(
        set.status.success(),
        "bridge set on BOM'd desired.toml failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    let after = std::fs::read(&desired_path).unwrap();
    assert!(
        !after.starts_with(&[0xef, 0xbb, 0xbf]),
        "desired.toml must be rewritten BOM-free after set"
    );
    assert!(
        String::from_utf8_lossy(&after).contains("K2"),
        "set must have applied: {:?}",
        String::from_utf8_lossy(&after)
    );
}

/// T4 hardening (mutation-gap closure): the AGENTS.md BOM rule on the desired.toml READ
/// path (read_user_str → strip_utf8_bom → TOML parse) at the BOUNDARY shapes the main BOM
/// drill does not cover: BOM+CRLF body, BOM-only, empty, and CRLF-without-BOM. Door:
/// `bridge set` (reads + rewrites desired.toml); every shape must parse, apply the mutation,
/// and be rewritten BOM-free. A CRLF body must SURVIVE the parse (its keys land in the
/// rewrite) — proof the content was read, not silently dropped.
#[test]
fn cli_desired_toml_bom_crlf_bom_only_and_empty_read_paths() {
    let tmp = TempDir::new("t4-bom-boundaries");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap().to_string();

    // minimal definition (id + one schema env) + bridge new
    let def_src = tmp.path().join("bom-boundary-def-src");
    std::fs::create_dir_all(&def_src).unwrap();
    std::fs::write(
        def_src.join("definition.toml"),
        "[id]\nname = \"bom-boundary-def\"\nversion = 1\n\n[[schema.env]]\nname = \"K\"\ntype = \"string\"\n",
    )
    .unwrap();
    std::fs::write(def_src.join("extract.toml"), "[level.default]\nregex = 'x'\n").unwrap();
    let seed = run(&[
        "definition", "commit",
        "--store", &store_s,
        "--from", def_src.to_str().unwrap(),
        "--reason", "bom boundary seed",
    ]);
    assert!(
        seed.status.success(),
        "definition commit failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let created = run(&[
        "bridge", "new",
        "--store", &store_s,
        "--bridge", "bom-bound",
        "--definition", "bom-boundary-def",
        "--model", "none",
        "--exe", "/bin/sh",
        "--cwd", "/",
        "--argv", "-c",
        "--argv", "true",
        "--env", "K=v",
        "--heartbeat", "3.0",
    ]);
    assert!(
        created.status.success(),
        "bridge new failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    let desired_rel = "bridges/bom-bound/desired.toml";
    let desired_path = store.join(desired_rel);

    // phase 1: BOM + CRLF body — BOM stripped, CRLF parsed, K survives, KX added
    let phase1 = "\u{feff}bridge = \"bom-bound\"\r\n[env]\r\nK = \"v\"\r\n";
    std::fs::write(&desired_path, phase1.as_bytes()).unwrap();
    git_raw(&store, &["add", "-A"]);
    git_raw(&store, &["commit", "-m", "inject BOM+CRLF desired.toml (boundary fixture)"]);
    let set1 = run(&[
        "bridge", "set", "--store", &store_s, "--bridge", "bom-bound",
        "--env", "KX=v1", "--reason", "boundary p1",
    ]);
    assert!(
        set1.status.success(),
        "BOM+CRLF desired.toml must parse: {}",
        String::from_utf8_lossy(&set1.stderr)
    );
    let after1 = std::fs::read(&desired_path).unwrap();
    assert!(
        !after1.starts_with(&[0xef, 0xbb, 0xbf]),
        "the rewrite must be BOM-free"
    );
    let txt1 = String::from_utf8_lossy(&after1).to_string();
    assert!(
        txt1.contains("KX") && txt1.contains("K"),
        "the CRLF body must survive the parse (K kept, KX added): {txt1:?}"
    );

    // phase 2: BOM-only — strips to the empty table; set adds the key
    std::fs::write(&desired_path, "\u{feff}".as_bytes()).unwrap();
    git_raw(&store, &["add", "-A"]);
    git_raw(&store, &["commit", "-m", "inject BOM-only desired.toml (boundary fixture)"]);
    let set2 = run(&[
        "bridge", "set", "--store", &store_s, "--bridge", "bom-bound",
        "--env", "KY=v2", "--reason", "boundary p2",
    ]);
    assert!(
        set2.status.success(),
        "BOM-only desired.toml must read as the empty table: {}",
        String::from_utf8_lossy(&set2.stderr)
    );
    let after2 = std::fs::read(&desired_path).unwrap();
    assert!(!after2.starts_with(&[0xef, 0xbb, 0xbf]), "the rewrite must be BOM-free");
    assert!(
        String::from_utf8_lossy(&after2).contains("KY"),
        "set must have applied: {:?}",
        String::from_utf8_lossy(&after2)
    );

    // phase 3: empty file — same door
    std::fs::write(&desired_path, b"").unwrap();
    git_raw(&store, &["add", "-A"]);
    git_raw(&store, &["commit", "-m", "inject empty desired.toml (boundary fixture)"]);
    let set3 = run(&[
        "bridge", "set", "--store", &store_s, "--bridge", "bom-bound",
        "--env", "KZ=v3", "--reason", "boundary p3",
    ]);
    assert!(
        set3.status.success(),
        "empty desired.toml must read as the empty table: {}",
        String::from_utf8_lossy(&set3.stderr)
    );
    let after3 = std::fs::read(&desired_path).unwrap();
    assert!(!after3.starts_with(&[0xef, 0xbb, 0xbf]), "the rewrite must be BOM-free");
    assert!(
        String::from_utf8_lossy(&after3).contains("KZ"),
        "set must have applied: {:?}",
        String::from_utf8_lossy(&after3)
    );

    // phase 4: CRLF WITHOUT BOM — the strip is a no-op; TOML handles CRLF natively
    std::fs::write(
        &desired_path,
        "bridge = \"bom-bound\"\r\n[env]\r\nK = \"v\"\r\n",
    )
    .unwrap();
    git_raw(&store, &["add", "-A"]);
    git_raw(&store, &["commit", "-m", "inject CRLF desired.toml (boundary fixture)"]);
    let set4 = run(&[
        "bridge", "set", "--store", &store_s, "--bridge", "bom-bound",
        "--env", "KW=v4", "--reason", "boundary p4",
    ]);
    assert!(
        set4.status.success(),
        "CRLF desired.toml must parse: {}",
        String::from_utf8_lossy(&set4.stderr)
    );
    let after4 = std::fs::read(&desired_path).unwrap();
    let txt4 = String::from_utf8_lossy(&after4).to_string();
    assert!(
        txt4.contains("KW") && txt4.contains("K"),
        "the CRLF body must survive: {txt4:?}"
    );
}
