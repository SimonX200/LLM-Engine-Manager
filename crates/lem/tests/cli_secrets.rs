//! secret/env_file/escape/symlink CLI drills — moved verbatim out of the former `tests/cli.rs` (T4c domain split). Helpers live in `tests/common/`.

mod common;
use common::*;

#[test]
fn cli_bridge_run_enforces_secret_mode_and_resolves_env_file_with_precedence_and_scrub() {
    let tmp = TempDir::new("t3-secrets-cli");
    let (_store, store_s) = seed_demo_store(&tmp);
    let state = tmp.path().join("state");
    let state_s = state.to_str().unwrap();
    let secrets = state.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();

    let secret_value = "lem-cli-resolved-secret-value";
    let env_file_value = "lem-cli-envfile-secret-value-77aa";
    let marker = tmp.path().join("spawn-marker");
    let received = tmp.path().join("received.txt");

    // secret starts at 0644 -> the mode gate must fail closed with secret_mode and no spawn
    write_mode_file(&secrets.join("demo_key"), secret_value, 0o644);
    write_mode_file(
        &secrets.join("probe.env"),
        "# comment line ignored\n\nFILE_KEY=lem-cli-envfile-secret-value-77aa\nFILE_KEY=second-value-loses\nFILE_TRAIL=kept trailing  \nAPI_KEY=from-env-file\n",
        0o600,
    );
    let script = format!(
        "touch {}; printf 'API=[%s]\\nFILE=[%s]\\nTRAIL=[%s]\\nPLAIN=[%s]\\n' \"$API_KEY\" \"$FILE_KEY\" \"$FILE_TRAIL\" \"$PLAIN\" > {}; echo \"FILE_LINE=$FILE_KEY\"; echo \"API_LINE=$API_KEY\"; echo \"PLAIN_LINE=$PLAIN\"",
        marker.display(),
        received.display()
    );
    let created = cli_new_sh_bridge(
        &store_s,
        "sec-gate",
        &script,
        &[
            ("API_KEY", "secret:demo_key"),
            ("ENV_FILE_REF", "env_file:probe.env"),
            ("PLAIN", "literal"),
        ],
    );
    assert!(
        created.status.success(),
        "bridge new sec-gate failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let pushed = cli_push_bridge(&store_s, state_s, "sec-gate");
    assert!(
        pushed.status.success(),
        "bridge push sec-gate failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );

    let refused = cli_run_bridge(state_s, "sec-gate");
    assert!(
        !refused.status.success(),
        "0644 secret file must be refused (secret_mode)"
    );
    assert_eq!(refused.status.code(), Some(1), "fail-closed internal exit");
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(stderr.contains("secret_mode"), "stderr must carry secret_mode: {stderr:?}");
    assert!(stderr.contains("0644") || stderr.contains("mode"), "{stderr:?}");
    assert!(!marker.exists(), "engine must never spawn when the secret mode gate fails");
    assert!(
        refused.stdout.is_empty(),
        "no stdout ok record on refused run: {}",
        String::from_utf8_lossy(&refused.stdout)
    );

    // 0400 (required-read only, group/other clear) passes; env_file resolves and merges keys
    write_mode_file(&secrets.join("demo_key"), secret_value, 0o400);
    let ran = cli_run_bridge(state_s, "sec-gate");
    assert!(
        ran.status.success(),
        "valid-mode run failed: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let run_rec = parse_single_record(&ran.stdout);
    assert_eq!(run_rec["exit_code"], json!(0));
    assert_eq!(run_rec["records"], json!(3), "FILE_LINE + API_LINE + PLAIN_LINE");
    assert_eq!(run_rec["bundle_degraded"], json!(false));
    assert!(marker.exists(), "engine spawned only after the mode gate passed");

    // engine env: env_file keys merged, first wins, trailing spaces preserved,
    // explicit secret: wins over env_file API_KEY=from-env-file, plain literal passes through
    let recv = std::fs::read_to_string(&received).unwrap();
    assert_eq!(
        recv,
        format!(
            "API=[{secret_value}]\nFILE=[{env_file_value}]\nTRAIL=[kept trailing  ]\nPLAIN=[literal]\n"
        ),
        "resolved engine env mismatch (precedence/verbatim rules)"
    );

    // rendered argv + bundle retain references only; no state file leaks either value
    let bundle: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state.join("bridges/sec-gate/bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(bundle["desired"]["env"]["API_KEY"], json!("secret:demo_key"));
    assert_eq!(bundle["desired"]["env"]["ENV_FILE_REF"], json!("env_file:probe.env"));
    let rendered: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state.join("bridges/sec-gate/rendered.argv.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rendered["env"]["API_KEY"], json!("secret:demo_key"));
    assert_eq!(rendered["env"]["ENV_FILE_REF"], json!("env_file:probe.env"));
    for needle in [secret_value, env_file_value] {
        let leaked = state_files_containing_excluding(&state, needle, &secrets);
        assert!(
            leaked.is_empty(),
            "resolved secret/env_file value leaked into bridge state: {leaked:?}"
        );
    }

    // conservative scrub set: env_file value printed by the engine is [redacted] in WAL;
    // plain literal value stays verbatim (never in the scrub set)
    let run_id = run_rec["run_id"].as_str().unwrap();
    let wal_file = Path::new(run_rec["wal"].as_str().unwrap()).join(format!("{run_id}.jsonl"));
    let wal_txt = std::fs::read_to_string(&wal_file).unwrap();
    assert!(!wal_txt.contains(secret_value), "WAL leaked secret: {wal_txt}");
    assert!(!wal_txt.contains(env_file_value), "WAL leaked env_file value: {wal_txt}");
    let wal_recs: Vec<serde_json::Value> = wal_txt
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let expected = ["FILE_LINE=[redacted]", "API_LINE=[redacted]", "PLAIN_LINE=literal"];
    assert_eq!(
        wal_recs.iter().map(|r| r["raw"].as_str().unwrap()).collect::<Vec<_>>(),
        expected,
        "env_file value must be scrubbed; plain literal must remain unscrubbed"
    );
}

#[test]
fn cli_bridge_run_refuses_symlink_escape_dotdot_secret_and_env_file_traversal() {
    let tmp = TempDir::new("t3-escape-cli");
    let (_store, store_s) = seed_demo_store(&tmp);
    let state = tmp.path().join("state");
    let state_s = state.to_str().unwrap();
    let secrets = state.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    write_mode_file(&secrets.join("ok_key"), "ok", 0o400);
    let marker = tmp.path().join("escape-spawn-marker");

    let script = format!("touch {}; echo escaped", marker.display());

    // `..` secret reference refused with secret_escape before any spawn
    let dot = cli_new_sh_bridge(
        &store_s,
        "escape-dot",
        &script,
        &[("S", "secret:../outside_secret")],
    );
    assert!(dot.status.success(), "{}", String::from_utf8_lossy(&dot.stderr));
    // `..` secret reference is now refused EARLIER than before: §4.4 validate-before-apply
    // rejects the lexical escape at PUSH — nothing is persisted, the bridge never even runs.
    let dot_push = cli_push_bridge(&store_s, state_s, "escape-dot");
    assert!(!dot_push.status.success(), "secret:../.. must be refused at push");
    let stderr = String::from_utf8(dot_push.stderr).unwrap();
    assert!(stderr.contains("bundle rejected by validation"), "expected reject: {stderr:?}");
    assert!(stderr.contains("ref_escape"), "expected ref_escape: {stderr:?}");
    assert!(
        !state.join("bridges/escape-dot/bundle.json").exists(),
        "rejected push must write NOTHING (§4.4)"
    );

    // `..` env_file traversal likewise refused at push
    let env_dot = cli_new_sh_bridge(
        &store_s,
        "escape-env",
        &script,
        &[("E", "env_file:../outside.env")],
    );
    assert!(env_dot.status.success(), "{}", String::from_utf8_lossy(&env_dot.stderr));
    let env_push = cli_push_bridge(&store_s, state_s, "escape-env");
    assert!(!env_push.status.success(), "env_file:../.. must be refused at push");
    let stderr = String::from_utf8(env_push.stderr).unwrap();
    assert!(stderr.contains("ref_escape"), "expected ref_escape: {stderr:?}");
    assert!(
        !state.join("bridges/escape-env/bundle.json").exists(),
        "rejected push must write NOTHING (§4.4)"
    );

    // BOOT gate: a bundle that was persisted through the RAW writer (bypassing apply) with an
    // escape reference must still be refused at run — validate-before-apply covers both doors.
    let seed = cli_new_sh_bridge(&store_s, "boot-gate", &script, &[("L", "secret:ok_key")]);
    assert!(seed.status.success(), "{}", String::from_utf8_lossy(&seed.stderr));
    assert!(
        cli_push_bridge(&store_s, state_s, "boot-gate").status.success(),
        "clean push for boot-gate seed"
    );
    let mut evaded = lem_bridge::bundle_store::load_bundle(&state, "boot-gate")
        .unwrap()
        .expect("seeded bundle")
        .bundle;
    evaded.desired
        .get_mut("env")
        .and_then(|e| e.as_object_mut())
        .expect("env table")
        .insert("L".into(), serde_json::json!("secret:../outside_secret"));
    // raw persist (primitive, no validation) — the envelope hash makes it parseable+loadable
    lem_bridge::bundle_store::persist_bundle(&state, &evaded).unwrap();
    let refused = cli_run_bridge(state_s, "boot-gate");
    assert!(!refused.status.success(), "escaped persisted bundle must be refused at boot");
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(
        stderr.contains("failed validation at boot"),
        "expected boot gate: {stderr:?}"
    );
    assert!(!marker.exists(), "engine spawned despite boot validation refusal");

    // symlink escape (`ln -s /etc/passwd`) inside the secrets dir is refused
    std::os::unix::fs::symlink("/etc/passwd", secrets.join("escape_link")).unwrap();
    let link = cli_new_sh_bridge(
        &store_s,
        "escape-link",
        &script,
        &[("L", "secret:escape_link")],
    );
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    assert!(cli_push_bridge(&store_s, state_s, "escape-link").status.success());
    let refused = cli_run_bridge(state_s, "escape-link");
    assert!(!refused.status.success(), "symlink-escape secret entry must be refused");
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(stderr.contains("secret_escape"), "expected secret_escape: {stderr:?}");
    assert!(stderr.contains("escapes") || stderr.contains("symlink"), "{stderr:?}");
    assert!(!marker.exists(), "engine spawned despite symlink escape refusal");
}
