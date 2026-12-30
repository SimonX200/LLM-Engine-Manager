//! tools describe/run/render CLI commands — moved verbatim out of `src/main.rs` (T4c).

use crate::{CliFail, R, actor, artifacts_path, c_emit, emit, open_store, opt, pos, print_ok, reason};
use lem_store::validate_commit_meta;
use std::path::PathBuf;

pub(crate) fn c_tools_describe(a: &[String]) -> R<()> {
    let name = pos(a, 2)
        .into_iter()
        .next()
        .ok_or_else(|| CliFail::new("usage", "usage: tools describe <name>"))?;
    match lem_registry::tools().into_iter().find(|t| t.name == name) {
        Some(t) => {
            print_ok(&serde_json::to_value(t)?)?;
            Ok(())
        }
        None => Err(CliFail::new("unknown_tool", format!("unknown tool {name}")).into()),
    }
}

pub(crate) fn c_tools_run(a: &[String]) -> R<()> {
    let ps = pos(a, 2);
    let name = ps
        .first()
        .cloned()
        .ok_or_else(|| CliFail::new("usage", "usage: tools run <name> [json]"))?;
    let args: serde_json::Value = match ps.get(1) {
        Some(j) => serde_json::from_str(j)?,
        None => serde_json::json!({}),
    };
    let store = open_store(a)?;
    c_emit(lem_registry::call(&name, &args, &store, &artifacts_path(a)))
}

pub(crate) fn c_tools_render(a: &[String]) -> R<()> {
    // §12.5: `interface/tools.json` is a committed rendering in the store. `--commit` renders,
    // stages and commits it THROUGH lem-store so the §5.1 actor/reason/Lem-Revision trailers
    // apply; the plain `--out` path remains the uncommitted write used by tools.json checks.
    let commit_flag = a.iter().any(|x| x == "--commit");
    if commit_flag && a.iter().any(|x| x == "--out") {
        // --commit always targets interface/tools.json: the two destination flags conflict.
        return c_emit(serde_json::json!({
            "ok": false,
            "error": {
                "code": "bad_args",
                "message": "--out cannot be combined with --commit (--commit always targets interface/tools.json)",
                "hint": "use `lem tools render --out <path>` (uncommitted) or `lem tools render --commit`",
            }
        }));
    }
    if commit_flag {
        let store = open_store(a)?;
        let rel = "interface/tools.json";
        let actor = actor(a);
        let reason = reason(a);
        let msg = "interface: tools.json rendering (§5)";
        // Atomic rejection: validate metadata BEFORE writing interface/tools.json.
        validate_commit_meta(msg, &actor, &reason)?;
        store.write_uncommitted(rel, lem_registry::render_json().as_bytes())?;
        let commit = store.commit_files(
            &[rel],
            msg,
            &actor,
            &reason,
        )?;
        let revision = store.staged_revision_of(rel)?;
        print_ok(&serde_json::json!({
            "interface": rel,
            "path": store.path.join(rel).display().to_string(),
            "commit": commit,
            "revision": revision,
        }))?;
        return Ok(());
    }
    let out = opt(a, "--out").unwrap_or_else(|| "interface/tools.json".into());
    let p = PathBuf::from(out);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, lem_registry::render_json())?;
    emit(&mut std::io::stdout().lock(), &format!("wrote {}\n", p.display()))?;
    Ok(())
}
