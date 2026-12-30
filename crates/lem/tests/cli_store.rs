//! store init / definition / extract / interface-commit / unit-rev CLI drills — moved verbatim out of the former `tests/cli.rs` (T4c domain split). Helpers live in `tests/common/`.

mod common;
use common::*;
use lem_proto::sha256_hex;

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
    let mut out_keys: Vec<&str> = rec.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    out_keys.sort_unstable();
    assert_eq!(
        out_keys,
        vec!["commit", "interface", "path", "revision"],
        "render --commit output keys: {rec}"
    );
    assert_eq!(rec["interface"], json!("interface/tools.json"));
    let commit = rec["commit"].as_str().unwrap();
    assert!(
        commit.len() == 16 && commit.chars().all(|c| c.is_ascii_hexdigit()),
        "16-hex commit id: {commit:?}"
    );
    assert_eq!(
        commit,
        git_text(&store, &["rev-parse", "--short=16", "HEAD"]).trim(),
        "reported commit must be HEAD"
    );

    // file on disk == CLI rendering == committed HEAD blob == registry render_json
    let cli = run(&["tools", "list", "--json"]);
    assert_eq!(cli.status.code(), Some(0), "tools list --json exit 0");
    assert_eq!(
        cli.stdout,
        lem_registry::render_json().as_bytes(),
        "CLI tools list --json != lem_registry::render_json()"
    );
    let file_bytes = std::fs::read(store.join("interface/tools.json")).unwrap();
    assert_eq!(file_bytes, cli.stdout, "interface/tools.json == tools list --json");
    let head_blob = git_raw(&store, &["show", "HEAD:interface/tools.json"]);
    assert_eq!(head_blob, file_bytes, "committed blob == rendering");

    // §5.1 trailers + exact subject; the interface commit touches exactly one file
    let body = git_text(&store, &["log", "-1", "--format=%s%n%n%b"]);
    assert_eq!(
        body.lines().next().unwrap(),
        "interface: tools.json rendering (§5)"
    );
    assert!(body.contains("actor: cli:operator"), "{body}");
    assert!(body.contains(&format!("reason: {reason}")), "{body}");
    assert!(body.contains("Lem-Actor: cli:operator"), "{body}");
    lem_date_trailer(&body);
    let rev = sha256_hex(&head_blob)[..16].to_string();
    assert_eq!(
        rec["revision"],
        json!(rev),
        "printed revision names committed bytes"
    );
    assert!(body.contains(&format!("Lem-Revision: {rev}")), "{body}");
    assert!(!body.contains("Lem-Definition:"), "interface commit is not a definition edit: {body}");
    let changed = git_text(&store, &["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "HEAD"]);
    assert_eq!(changed.lines().collect::<Vec<_>>(), vec!["interface/tools.json"], "{changed}");
    let tracked = git_text(&store, &["ls-files"]);
    assert!(tracked.lines().any(|l| l == "interface/tools.json"), "interface/tools.json not tracked: {tracked}");
    let status = git_text(&store, &["status", "--porcelain"]);
    assert!(status.trim().is_empty(), "store left dirty: {status}");
}

#[test]
fn extract_only_edit_changes_unit_rev_in_trailer_and_bundle_after_repush() {
    let tmp = TempDir::new("extract-unitrev");
    let store = init_store(&tmp);
    let store_s = store.to_str().unwrap();
    let def_rel = "definitions/demo-def/definition.toml";
    let ext_rel = "definitions/demo-def/extract.toml";

    let def_src = tmp.path().join("unit-def-src");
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
    let def_before = std::fs::read(store.join(def_rel)).unwrap();
    let ext_before = std::fs::read(store.join(ext_rel)).unwrap();
    let mut unit_before = def_before.clone();
    unit_before.extend_from_slice(&ext_before);
    let want_before = sha256sum_16(&tmp, "unit-before", &unit_before);
    assert_eq!(want_before.len(), 16);

    // seed bridge + push: bundle carries the seed unit hash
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
        "--model-sha",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "--exe",
        "/bin/sh",
        "--cwd",
        "/",
        "--argv",
        "-c",
        "--argv",
        "echo hello",
        "--heartbeat",
        "3.0",
    ]);
    assert!(
        created.status.success(),
        "bridge new demo-run failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let state = tmp.path().join("state");
    let bundle_path = state.join("bridges/demo-run/bundle.json");
    let artifacts = tmp.path().join("artifacts");

    let pushed1 = run(&[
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
        pushed1.status.success(),
        "bridge push (seed) failed: {}",
        String::from_utf8_lossy(&pushed1.stderr)
    );
    let push1 = parse_single_record(&pushed1.stdout);
    assert_eq!(push1["definition_rev"], json!(want_before));
    let bundle1: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(bundle1["definition_rev"], json!(want_before));
    assert_eq!(
        bundle1["extraction_spec"],
        json!("[level.default]\nregex = 'x'\n")
    );
    let bundle_sha_seed = push1["bundle_sha256"].as_str().unwrap().to_string();

    // extraction-rule edit (also bumps [id].version display metadata, as documented by CLI;
    // unit hash covers BOTH committed blobs, so extract bytes must participate).
    let appended = "[error.oom]\nany_of = [\"out of memory\"]\nunless = [\"no error\"]\nevent = \"oom\"";
    let edit = run(&[
        "extract",
        "append",
        "--store",
        store_s,
        "--name",
        "demo-def",
        "--block",
        appended,
        "--reason",
        "unit extract edit",
    ]);
    assert!(
        edit.status.success(),
        "extract append failed: {}",
        String::from_utf8_lossy(&edit.stderr)
    );

    let def_after = std::fs::read(store.join(def_rel)).unwrap();
    let ext_after = std::fs::read(store.join(ext_rel)).unwrap();
    assert_ne!(def_after, def_before, "extract append bumps [id].version metadata bytes");
    assert_ne!(ext_after, ext_before, "extract.toml bytes must change");
    let ext_text = String::from_utf8(ext_after.clone()).unwrap();
    assert!(ext_text.contains("[error.oom]"), "{ext_text}");
    let def_toml: toml::Value = std::str::from_utf8(&def_after).unwrap().parse().unwrap();
    assert_eq!(
        def_toml["id"]["version"].as_integer(),
        Some(2),
        "display version bump only — [id].version is metadata, never a revision"
    );

    let mut unit_after = def_after.clone();
    unit_after.extend_from_slice(&ext_after);
    let want_after = sha256sum_16(&tmp, "unit-after", &unit_after);
    assert_ne!(want_after, want_before, "extract edit must change the unit revision");
    assert_ne!(
        want_after,
        sha256sum_16(&tmp, "def-only-after", &def_after),
        "unit hash must include extract.toml bytes, not definition.toml alone"
    );

    // Trailer must name the unit hash over committed/staged blobs (git show HEAD:…), checked
    // against an independent sha256sum over those committed bytes.
    let committed_def = git_raw(&store, &["show", &format!("HEAD:{def_rel}")]);
    let committed_ext = git_raw(&store, &["show", &format!("HEAD:{ext_rel}")]);
    assert_eq!(committed_def, def_after, "committed definition blob == worktree bytes");
    assert_eq!(committed_ext, ext_after, "committed extract blob == worktree bytes");
    let mut committed_unit = committed_def.clone();
    committed_unit.extend_from_slice(&committed_ext);
    let committed_rev = sha256sum_16(&tmp, "unit-committed", &committed_unit);
    assert_eq!(committed_rev, want_after, "committed-blob unit hash matches byte recipe");

    let body = git_text(&store, &["log", "-1", "--format=%s%n%n%b"]);
    assert_eq!(body.lines().next().unwrap(), "extract: append rule to demo-def");
    assert!(
        body.contains(&format!("Lem-Definition: demo-def@{want_after}")),
        "trailer must carry the new unit rev {want_after}: {body}"
    );
    assert!(
        !body.contains(&format!("Lem-Definition: demo-def@{want_before}")),
        "trailer must not carry the stale pre-edit unit rev: {body}"
    );
    assert!(
        !body.contains(&format!(
            "Lem-Definition: demo-def@{}",
            sha256sum_16(&tmp, "def-only-after-2", &def_after)
        )),
        "trailer must not be a definition.toml-only hash: {body}"
    );

    // Re-push: bundle definition_rev moves to the new unit hash, spec carries the appended
    // rule, and content_sha256 (bundle_sha256) changes accordingly.
    let pushed2 = run(&[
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
        pushed2.status.success(),
        "bridge push (post-edit) failed: {}",
        String::from_utf8_lossy(&pushed2.stderr)
    );
    let push2 = parse_single_record(&pushed2.stdout);
    assert_eq!(push2["definition_rev"], json!(want_after));
    assert_ne!(push2["definition_rev"], push1["definition_rev"]);
    assert_ne!(
        push2["bundle_sha256"],
        json!(bundle_sha_seed),
        "re-pushed bundle content hash must change with definition_rev + extraction_spec"
    );
    let bundle2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(bundle2["definition_rev"], json!(want_after));
    assert_eq!(bundle2["definition_rev"], push2["definition_rev"]);
    let spec = bundle2["extraction_spec"].as_str().unwrap();
    assert!(spec.contains("[error.oom]"), "bundle extraction_spec missing appended rule: {spec}");
    assert!(
        bundle2["definition_rev"].as_str().unwrap().len() == 16,
        "bundle definition_rev must stay a 16-char hash string"
    );

    // Online run after re-push binds the new unit hash in run open, meta and log records.
    let ran = run(&[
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
        "--reason",
        "unit post-edit run",
    ]);
    assert!(
        ran.status.success(),
        "online run after repush failed: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let run_rec = parse_single_record(&ran.stdout);
    let run_id = run_rec["run_id"].as_str().unwrap().to_string();
    let art_sha = run_rec["artifact_sha256"].as_str().unwrap();
    let art_path = artifacts.join(&art_sha[..2]).join(format!("{art_sha}.jsonl"));
    let recs: Vec<serde_json::Value> = std::fs::read_to_string(&art_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(recs.len(), 1, "one delivered line: {recs:?}");
    assert_eq!(recs[0]["raw"], json!("hello"));
    assert_eq!(recs[0]["definition_rev"], json!(want_after));
    assert!(recs[0].get("update_idx").is_none(), "plain first line omits update_idx 0: {}", recs[0]);

    let idx_text = std::fs::read_to_string(store.join("bridges/demo-run/history/index.jsonl"))
        .expect("history/index.jsonl");
    let lines: Vec<serde_json::Value> = idx_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let open = lines
        .iter()
        .find(|l| l["kind"] == json!("open") && l["run_id"] == json!(run_id))
        .expect("open record");
    assert_eq!(open["definition_rev"], json!(want_after));
    let meta_path = store.join(format!("bridges/demo-run/history/runs/{run_id}/meta.json"));
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["open"]["definition_rev"], json!(want_after));
    assert_store_clean(&store);
}
