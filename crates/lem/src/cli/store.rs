//! store init/log CLI commands — moved verbatim out of `src/main.rs` (T4c).

use crate::{R, emit, open_store, opt, store_path};
use lem_store::Store;

pub(crate) fn c_store_init(a: &[String]) -> R<()> {
    let p = store_path(a);
    if p.join(".git").exists() {
        emit(
            &mut std::io::stdout().lock(),
            &format!("store already initialized: {}\n", p.display()),
        )?;
        return Ok(());
    }
    Store::init(&p)?;
    emit(
        &mut std::io::stdout().lock(),
        &format!("initialized git store at {}\n", p.display()),
    )?;
    Ok(())
}

pub(crate) fn c_store_log(a: &[String]) -> R<()> {
    let n = opt(a, "--n").and_then(|v| v.parse().ok()).unwrap_or(20usize);
    emit(
        &mut std::io::stdout().lock(),
        &format!("{}\n", open_store(a)?.log(n)?),
    )?;
    Ok(())
}
