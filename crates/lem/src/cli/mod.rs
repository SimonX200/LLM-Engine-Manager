//! `lem` CLI subcommand implementations, split out of the former `src/main.rs` monolith
//! (T4c entrypoint hygiene). `main.rs` keeps `fn main` + `fn dispatch` + the shared argv/exit
//! plumbing; each command group lives in its own module here. Bodies are verbatim — only the
//! `use` headers and `pub(crate)` visibility were added so `dispatch` can call them.

pub(crate) mod bridge;
pub(crate) mod commit;
pub(crate) mod render;
pub(crate) mod store;
