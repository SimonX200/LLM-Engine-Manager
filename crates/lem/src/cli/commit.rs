//! definition commit / extract append CLI commands — moved verbatim out of `src/main.rs` (T4c).

use crate::{CliFail, R, actor, open_store, opt, print_ok, read_user_str, reason};
use lem_store::validate_commit_meta;
use lem_store::validate_definition_name;
use std::path::PathBuf;

pub(crate) fn c_definition_commit(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let from = PathBuf::from(
        opt(a, "--from").ok_or_else(|| CliFail::new("usage", "usage: --from <dir>"))?,
    );
    let def_src_raw = std::fs::read_to_string(from.join("definition.toml"))?;
    // BOM-stripped for the parse (user-editable config rule); the committed definition.toml is
    // re-serialized below anyway. extract.toml bytes are written RAW (git carries the user's
    // bytes; readers strip on read).
    let def_src = lem_proto::strip_utf8_bom(&def_src_raw);
    let ext_src = std::fs::read_to_string(from.join("extract.toml"))?;
    let v: toml::Value = def_src.parse()?;
    let name = v
        .get("id")
        .and_then(|i| i.get("name"))
        .and_then(|n| n.as_str())
        .ok_or("definition.toml needs [id].name")?
        .to_string();
    // Atomic rejection: validate name + metadata BEFORE any definitions/<name>/ write or bump.
    validate_definition_name(&name)?;
    let actor = actor(a);
    let reason = reason(a);
    let msg = format!("definition: {name} updated");
    validate_commit_meta(&msg, &actor, &reason)?;
    let def_rel = format!("definitions/{name}/definition.toml");
    let ext_rel = format!("definitions/{name}/extract.toml");
    let mut v = v;
    if store.exists(&def_rel) {
        // every accepted edit bumps the revision (§4.3)
        let old_src = read_user_str(&store, &def_rel)?;
        let old: toml::Value = old_src.parse()?;
        if let Some(toml::Value::Integer(cur)) = old.get("id").and_then(|i| i.get("version")) {
            if let Some(toml::Value::Table(t)) = v.get_mut("id") {
                t.insert("version".into(), toml::Value::Integer(cur + 1));
            }
        }
    }
    store.write_uncommitted(&def_rel, toml::to_string_pretty(&v)?.as_bytes())?;
    store.write_uncommitted(&ext_rel, ext_src.as_bytes())?;
    let commit = store.commit_files(
        &[def_rel.as_str(), ext_rel.as_str()],
        &msg,
        &actor,
        &reason,
    )?;
    print_ok(&serde_json::json!({"definition": name, "commit": commit}))?;
    Ok(())
}

pub(crate) fn c_extract_append(a: &[String]) -> R<()> {
    let store = open_store(a)?;
    let name = opt(a, "--name")
        .ok_or_else(|| CliFail::new("usage", "usage: --name"))?;
    let block = opt(a, "--block")
        .ok_or_else(|| CliFail::new("usage", "usage: --block '<toml>'"))?;
    // Atomic rejection: validate the definition name + metadata BEFORE any write.
    validate_definition_name(&name)?;
    let actor = actor(a);
    let reason = reason(a);
    let msg = format!("extract: append rule to {name}");
    validate_commit_meta(&msg, &actor, &reason)?;
    let rel = format!("definitions/{name}/extract.toml");
    if !store.exists(&rel) {
        return Err(format!("no extract.toml for {name} (commit the definition first)").into());
    }
    let cur_src = read_user_str(&store, &rel)?;
    let mut cur = cur_src;
    cur.push_str("\n");
    cur.push_str(&block);
    cur.push('\n');
    store.write_uncommitted(&rel, cur.as_bytes())?;
    // the definition revision bumps with its extraction rules too (§5.2)
    let drel = format!("definitions/{name}/definition.toml");
    if let Ok(mut dv) = read_user_str(&store, &drel) {
        if let Ok(mut v) = dv.parse::<toml::Value>() {
            if let Some(toml::Value::Table(t)) = v.get_mut("id") {
                let cur_v = t
                    .get("version")
                    .and_then(|x| x.as_integer())
                    .unwrap_or(0);
                t.insert("version".into(), toml::Value::Integer(cur_v + 1));
                dv = toml::to_string_pretty(&v)?;
                store.write_uncommitted(&drel, dv.as_bytes())?;
            }
        }
    }
    let commit = store.commit_files(
        &[rel.as_str(), drel.as_str()],
        &msg,
        &actor,
        &reason,
    )?;
    print_ok(&serde_json::json!({"definition": name, "commit": commit, "extract_sha256_16": store.staged_revision_of(&rel)?}))?;
    Ok(())
}
