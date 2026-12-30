//! §4.4 secrets model (full v1): contained resolution of `secret:<name>` and `env_file:<path>`
//! references, the read-only secret-directory mode gate, `missing_secret` waiting support, and
//! the conservative scrub set for log records.
//!
//! Rules (§4.4):
//! - `bundle.json` never carries a resolved value — only `secret:<name>` or `env_file:<path>`.
//! - `secret:<name>` resolves locally from the read-only secrets dir `<root>/<name>`. The mode
//!   gate is the PINNED §4.4 interpretation (review M13/M15 matrix): a secret file is accepted
//!   only when ALL of these hold —
//!   - `mode & 0o077 == 0`  (owner-only: no group/other bits at all — 0040 group-readable REJECTED)
//!   - `mode & 0o111 == 0`  (no exec bits — 0700/0707/0100 rejected)
//!   - `mode & 0o7000 == 0` (no setuid/setgid/sticky — 4600/2600/1600 rejected)
//!   - `mode & 0o400 != 0`  (owner must be able to read — 0200 write-only rejected)
//!   ⇒ the accepted set is exactly {0400, 0600} (the "0400/0600 class"); everything else fails
//!   closed with `secret_mode`. The size cap is 64 KiB (`secret_size`), and entries must be
//!   regular files (`secret_not_regular`).
//! - Reads are fd-based (review M14, TOCTOU mitigation): after containment canonicalization the
//!   file is opened with O_NOFOLLOW, the OPEN fd is fstat'ed for the regular/mode/size gates and
//!   the content is read from that SAME fd capped at 64 KiB + 1 bytes — a path swapped after
//!   canonicalization fails at open, and growth past the cap fails closed instead of being read.
//!   The residual race window (content changing between fstat and read) is mitigated, not
//!   unit-testable; the cap bounds the damage either way.
//! - Containment: path resolution canonicalizes both the root and the target and requires the
//!   canonical target to stay under the root. Any symlink escape, absolute/`..` secret reference
//!   or contained-root escape fails closed (`secret_escape` / `env_file_escape`) rather than
//!   becoming a path-traversal surprise at spawn.
//! - K8s projected-volume layout (review M13): the secrets-dir scan SKIPS entries whose file NAME
//!   starts with '.' (volume-internal `..data` symlinks and `..2024_01_01_00_00_00` timestamp
//!   dirs) instead of failing the whole scan; every non-dot entry still gets the full fail-closed
//!   scan (containment, regular, mode, size). A referenced secret may legitimately be a symlink
//!   THROUGH `..data` into a timestamp dir — canonical containment still applies, and the mode
//!   gate applies to the referenced file wherever it resolves.
//! - A missing secret or env_file is a refusal, never an empty string: `missing_secret` (the
//!   supervisor maps it to `waiting_for_secret`, §4.4 boot policy). EVERY `missing` entry is
//!   prefixed — `secret:<name>` for secret refs, `env_file:<path>` for env_file refs (review E5
//!   unified shape) — sorted and deduped, in both the error type and the `status.json` the
//!   waiting_for_secret path writes. Containment violations (escapes) and non-regular targets are
//!   ERROR class (`secret_escape` / `env_file_escape` / `*_not_regular`), NEVER missing/waiting.
//! - `env_file:<path>` grammar (pinned, review M13/W3): a leading UTF-8 BOM is stripped on read
//!   (AGENTS.md user-config rule); a NUL byte ANYWHERE rejects the file (`env_file.nul` — env
//!   files are KEY=VALUE text, never binary); blank lines and `#` comment lines are skipped; a
//!   non-blank non-comment line without '=' rejects with its 1-based line number
//!   (`env_file.malformed`); a key containing ANY whitespace (leading, trailing or interior)
//!   rejects with its line number; an empty key (`=VALUE`) is skipped (no key to merge); lines
//!   split on the FIRST '=' and values are kept verbatim (only trailing `\r\n` trimmed, so
//!   trailing spaces and any '=' inside the value survive); a last line without a trailing
//!   newline is accepted; first occurrence of a KEY wins. Parsed keys merge into the resolved env
//!   map. Precedence, documented: an explicit env entry — `secret:` or plain literal — wins over
//!   an `env_file` value for the same key; env_file keys are merged only where the env map does
//!   not already define that key. The env_file directive's carrier key itself is consumed (not
//!   passed literally). TWO env_file directives merge in CARRIER-KEY order: `desired.env` is a
//!   JSON object and serde_json::Map's default is a BTreeMap, so iteration — and therefore the
//!   env_file load order — is alphabetical by env KEY, never declaration order; when two files
//!   set the same KEY, the alphabetically-first carrier's file wins (first-wins).
//! - A bare `secret:` / `env_file:` prefix with an empty name/path is refused at validate time
//!   (`desired.ref_empty`, validate.rs) AND refused defensively here (`secret_escape` /
//!   `env_file_escape`) — a missing name is never an empty string (review E7).
//! - Conservative v1 scrub rule (documented): EVERY value resolved from a `secret:` ref or an
//!   `env_file:` source enters the scrub set (even an env_file value overridden by a secret or
//!   plain entry — env_file may carry secrets), while plain literal env values NEVER do.
//!   Blank/whitespace-only values are dropped from the scrub set (scrubbing an empty needle
//!   would corrupt every line), deduped and sorted longest-first for a deterministic single pass.
//!
//! `scrub_secrets`, `scrub_json_text` and `collect_secret_values` (the old lib.rs trio) live
//! here as the single source; `lem-bridge/src/lib.rs` calls them through the resolver.

use crate::R;
use lem_proto::Bundle;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// §4.4 secret size cap: 64 KiB per secret / env_file source.
pub const MAX_SECRET_BYTES: usize = 64 * 1024;
/// Group/other permission bits must all be clear (mode & 0o077 == 0) — owner-only secrets.
pub const SECRET_MODE_FORBIDDEN_MASK: u32 = 0o077;
/// Owner must at least be able to read the secret file (0400/0600 ok; 0200 write-only refused).
pub const SECRET_OWNER_READ_BIT: u32 = 0o400;
/// Exec bits must be clear (mode & 0o111 == 0) — a secret file is never executable (pinned §4.4
/// interpretation, review M13/M15: 0700/0707/0100 refused).
pub const SECRET_MODE_EXEC_MASK: u32 = 0o111;
/// setuid/setgid/sticky must be clear (mode & 0o7000 == 0) — special bits refused (4600/2600/1600).
pub const SECRET_MODE_SPECIAL_MASK: u32 = 0o7000;

/// The PINNED §4.4 mode interpretation (review M13/M15 matrix), single source for the open-time
/// dir scan, the declared-name check and the resolve-time fd gate: accepted ⇔ owner-only
/// (`0o077` clear — 0040 group-readable is REJECTED), no exec bits (`0o111` clear), no
/// setuid/setgid/sticky (`0o7000` clear) and owner-readable (`0o400` set). The accepted set is
/// therefore exactly {0400, 0600} — the "0400/0600 class".
pub fn secret_mode_ok(mode: u32) -> bool {
    mode & SECRET_MODE_FORBIDDEN_MASK == 0
        && mode & SECRET_MODE_EXEC_MASK == 0
        && mode & SECRET_MODE_SPECIAL_MASK == 0
        && mode & SECRET_OWNER_READ_BIT != 0
}

/// The fail-closed `secret_mode` message naming every rule of the pinned matrix (kept in one
/// place so the open scan, the declared-name check and the fd gate report identically).
fn secret_mode_message(path: &Path, mode: u32) -> SecretError {
    SecretError::new(
        "secret_mode",
        format!(
            "secret file {} mode {:04o}: §4.4 owner-only class required — mode & 0o077 == 0 \
             (no group/other bits), mode & 0o111 == 0 (no exec bits), mode & 0o7000 == 0 \
             (no setuid/setgid/sticky), owner-readable (0400/0600 accepted)",
            path.display(),
            mode
        ),
    )
}

/// Typed fail-closed error with a stable code. `missing_secret` carries the missing refs list
/// (`missing`) so `waiting_for_secret` status and the error message stay one source. EVERY entry
/// of `missing` is prefixed — `secret:<name>` for secret refs, `env_file:<path>` for env_file
/// refs (review E5 unified shape) — sorted and deduped; escapes are ERROR class and never ride
/// `missing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretError {
    pub code: &'static str,
    pub message: String,
    pub missing: Vec<String>,
}

impl SecretError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        SecretError {
            code,
            message: message.into(),
            missing: Vec::new(),
        }
    }
    pub fn code(&self) -> &'static str {
        self.code
    }
    fn missing_refs(missing: Vec<String>) -> Self {
        let message = missing.join(",");
        SecretError {
            code: "missing_secret",
            message,
            missing,
        }
    }
    fn escape(code: &'static str, message: impl Into<String>) -> Self {
        SecretError::new(code, message)
    }
}
impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for SecretError {}

fn missing_secret_name(name: &str) -> SecretError {
    // E5 unified shape: secret refs are ALWAYS prefixed `secret:<name>` in `missing`
    SecretError::missing_refs(vec![format!("secret:{name}")])
}
fn missing_env_file_ref(path: &str) -> SecretError {
    SecretError::missing_refs(vec![format!("env_file:{path}")])
}

fn canonical_existing_dir(dir: &Path) -> Result<PathBuf, SecretError> {
    let meta = fs::metadata(dir).map_err(|e| {
        SecretError::new(
            "secret_dir_missing",
            format!("secrets dir {} must exist: {e}", dir.display()),
        )
    })?;
    if !meta.is_dir() {
        return Err(SecretError::new(
            "secret_dir_missing",
            format!("secrets path {} is not a directory", dir.display()),
        ));
    }
    fs::canonicalize(dir).map_err(|e| {
        SecretError::new(
            "secret_dir_missing",
            format!("canonicalize secrets dir {}: {e}", dir.display()),
        )
    })
}

fn check_secret_file_meta(path: &Path, meta: &fs::Metadata) -> Result<(), SecretError> {
    if !meta.file_type().is_file() {
        return Err(SecretError::new(
            "secret_not_regular",
            format!("secret path {} is not a regular file", path.display()),
        ));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if !secret_mode_ok(mode) {
        return Err(secret_mode_message(path, mode));
    }
    if meta.len() > MAX_SECRET_BYTES as u64 {
        return Err(SecretError::new(
            "secret_size",
            format!(
                "secret file {} is {} bytes, cap is {} bytes",
                path.display(),
                meta.len(),
                MAX_SECRET_BYTES
            ),
        ));
    }
    Ok(())
}

/// Lexical containment for a secret reference name: `<name>` is a relative filename;
/// absolute paths, `..` components and empty names are refused (canonical containment below
/// also catches symlink escapes).
pub(crate) fn check_secret_ref_lexical(name: &str) -> Result<(), SecretError> {
    if name.is_empty() {
        return Err(SecretError::escape(
            "secret_escape",
            "empty secret reference name",
        ));
    }
    let p = Path::new(name);
    if p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(SecretError::escape(
            "secret_escape",
            format!("secret reference {name:?} escapes the secrets root (absolute or .. refused)"),
        ));
    }
    Ok(())
}

fn canonical_under(path: &Path, root: &Path, code: &'static str, what: &str) -> Result<PathBuf, SecretError> {
    let canon = fs::canonicalize(path).map_err(|e| {
        SecretError::escape(
            code,
            format!("{what} {} cannot be canonicalized inside {}: {e}", path.display(), root.display()),
        )
    })?;
    if canon == root || !canon.starts_with(root) {
        return Err(SecretError::escape(
            code,
            format!(
                "{what} {} escapes root {} (symlink or ..): resolves to {}",
                path.display(),
                root.display(),
                canon.display()
            ),
        ));
    }
    Ok(canon)
}

// ------------------------------------------------------------------ fd-based gated read (E4)

/// Which kind of gated file is being read — drives the error-code family and whether the
/// §4.4 mode matrix applies (secrets: yes; env_file: no — env files carry no mode gate, only
/// regular-file + size + containment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatedFile {
    Secret,
    EnvFile,
}

impl GatedFile {
    fn label(&self) -> &'static str {
        match self {
            GatedFile::Secret => "secret",
            GatedFile::EnvFile => "env_file",
        }
    }
    fn read_code(&self) -> &'static str {
        match self {
            GatedFile::Secret => "secret_read",
            GatedFile::EnvFile => "env_file_read",
        }
    }
    fn not_regular_code(&self) -> &'static str {
        match self {
            GatedFile::Secret => "secret_not_regular",
            GatedFile::EnvFile => "env_file_not_regular",
        }
    }
    fn size_code(&self) -> &'static str {
        match self {
            GatedFile::Secret => "secret_size",
            GatedFile::EnvFile => "env_file_size",
        }
    }
}

/// S_IFREG / file-type bits of an `st_mode` word (the crate has no S_IFREG constant exposed).
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;

/// Open `path` read-only with O_NOFOLLOW (same pattern as the bundle_store state reader: a
/// planted symlink can never be followed even if it appeared after canonicalization).
fn open_nofollow(path: &Path, kind: GatedFile) -> Result<std::fs::File, SecretError> {
    use std::os::unix::fs::OpenOptionsExt;
    // NOFOLLOW: never follow a planted symlink. NONBLOCK (round-2 MAJOR-4): opening a FIFO
    // read-write-blocking would hang the bridge before the fstat regular-gate ever runs —
    // NONBLOCK makes FIFO open return ENXIO instead (regular files are unaffected).
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        )
        .open(path)
        .map_err(|e| {
            SecretError::new(
                kind.read_code(),
                format!("open {} (O_NOFOLLOW): {e}", path.display()),
            )
        })
}

/// fstat the OPEN fd (review M14): the regular/mode/size gates see the SAME inode the read
/// below consumes — no path-based stat between open and read. `kind == Secret` additionally
/// enforces the pinned §4.4 mode matrix (`secret_mode_ok`).
fn gate_opened_fd(file: &std::fs::File, path: &Path, kind: GatedFile) -> Result<(), SecretError> {
    let st = rustix::fs::fstat(file).map_err(|e| {
        SecretError::new(
            kind.read_code(),
            format!("fstat {}: {e}", path.display()),
        )
    })?;
    if st.st_mode & S_IFMT != S_IFREG {
        return Err(SecretError::new(
            kind.not_regular_code(),
            format!("{} path {} is not a regular file", kind.label(), path.display()),
        ));
    }
    let mode = (st.st_mode & 0o7777) as u32;
    if kind == GatedFile::Secret && !secret_mode_ok(mode) {
        return Err(secret_mode_message(path, mode));
    }
    if st.st_size < 0 || st.st_size as u64 > MAX_SECRET_BYTES as u64 {
        return Err(SecretError::new(
            kind.size_code(),
            format!(
                "{} {} is {} bytes, cap is {} bytes",
                kind.label(),
                path.display(),
                st.st_size,
                MAX_SECRET_BYTES
            ),
        ));
    }
    Ok(())
}

/// Read from the SAME fd, capped at 64 KiB + 1 bytes. The +1 is the tripwire: a file that grew
/// past the fstat gate can never ingest more than MAX+1 bytes, and the extra byte fails the
/// size gate closed (review M14: the race is mitigated, not unit-testable; the cap bounds it).
fn read_capped_fd(file: &std::fs::File, path: &Path, kind: GatedFile) -> Result<Vec<u8>, SecretError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let mut capped = (&*file).take((MAX_SECRET_BYTES as u64) + 1);
    capped.read_to_end(&mut bytes).map_err(|e| {
        SecretError::new(
            kind.read_code(),
            format!("read {}: {e}", path.display()),
        )
    })?;
    if bytes.len() > MAX_SECRET_BYTES {
        return Err(SecretError::new(
            kind.size_code(),
            format!(
                "{} {} grew past the {}-byte cap between fstat and read (capped read \
                 returned {} bytes)",
                kind.label(),
                path.display(),
                MAX_SECRET_BYTES,
                bytes.len()
            ),
        ));
    }
    Ok(bytes)
}

/// The whole gated read in one call: O_NOFOLLOW open → fstat the fd (regular + mode + size)
/// → capped read from the same fd. Replaces the old stat-then-read pair (review M14).
fn read_gated_file(path: &Path, kind: GatedFile) -> Result<Vec<u8>, SecretError> {
    let file = open_nofollow(path, kind)?;
    gate_opened_fd(&file, path, kind)?;
    read_capped_fd(&file, path, kind)
}

/// Validate every entry in the secrets root: canonical containment (rejecting any symlink/`..`
/// escape), regular file, the pinned mode matrix (`secret_mode_ok`: owner-only 0400/0600 class,
/// no exec, no specials), and size <= 64 KiB. K8s projected-volume layout (review M13): entries
/// whose FILE NAME starts with '.' are volume-internal (`..data` symlink, `..2024_01_01_00_00_00`
/// timestamp dirs) and are SKIPPED instead of failing the whole scan; every non-dot entry still
/// gets the full fail-closed scan. A referenced secret may be a symlink THROUGH `..data` into a
/// timestamp dir — canonical containment below still applies to it.
fn scan_secret_dir_entries(root: &Path) -> Result<(), SecretError> {
    let rd = fs::read_dir(root).map_err(|e| {
        SecretError::new(
            "secret_read",
            format!("read secrets dir {}: {e}", root.display()),
        )
    })?;
    let mut entries: Vec<PathBuf> = Vec::new();
    for e in rd {
        let e = e.map_err(|e| {
            SecretError::new(
                "secret_read",
                format!("read secrets dir entry in {}: {e}", root.display()),
            )
        })?;
        entries.push(e.path());
    }
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if name.starts_with('.') {
            // K8s projected-volume internal entry — skipped, never scanned (review M13).
            continue;
        }
        let canon = canonical_under(&path, root, "secret_escape", "secret entry")?;
        let meta = fs::metadata(&canon).map_err(|e| {
            SecretError::new(
                "secret_read",
                format!("metadata {}: {e}", canon.display()),
            )
        })?;
        check_secret_file_meta(&canon, &meta)?;
    }
    Ok(())
}

/// Optional declared name validation: lexical containment plus, if the entry exists, canonical
/// containment + regular/mode/size. A missing declared name is NOT an open error — missing
/// secrets are refusals at resolution time (`waiting_for_secret`, §4.4).
fn check_declared_name(root: &Path, name: &str) -> Result<(), SecretError> {
    check_secret_ref_lexical(name)?;
    let candidate = root.join(name);
    match fs::symlink_metadata(&candidate) {
        Ok(_) => {
            let canon = canonical_under(&candidate, root, "secret_escape", "declared secret")?;
            let meta = fs::metadata(&canon).map_err(|e| {
                SecretError::new(
                    "secret_read",
                    format!("metadata {}: {e}", canon.display()),
                )
            })?;
            check_secret_file_meta(&canon, &meta)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(SecretError::new(
            "secret_read",
            format!("stat declared secret {}: {e}", candidate.display()),
        )),
    }
}

/// Parse an `env_file` body (pinned grammar, review M13/W3):
/// - a leading UTF-8 BOM is stripped on read (AGENTS.md user-config rule);
/// - a NUL byte ANYWHERE rejects the whole file (`env_file.nul` — env files are KEY=VALUE text,
///   never binary);
/// - blank lines and `#` comment lines are skipped;
/// - a non-blank non-comment line WITHOUT '=' rejects with its 1-based line number
///   (`env_file.malformed`);
/// - a key containing ANY whitespace (leading, trailing or interior) rejects with its line number
///   — keys are written verbatim, never padded;
/// - an empty key (`=VALUE`) is skipped (no key to merge — documented, not an error);
/// - lines split on the FIRST '='; values are kept verbatim (only trailing `\r\n` trimmed, so
///   trailing spaces and any '=' inside the value survive);
/// - a last line without a trailing newline is accepted;
/// - first occurrence of a KEY wins.
fn parse_env_file(text: &str) -> Result<BTreeMap<String, String>, SecretError> {
    let text = lem_proto::strip_utf8_bom(text);
    if text.contains('\0') {
        return Err(SecretError::new(
            "env_file.nul",
            "env_file contains a NUL byte (env files are KEY=VALUE text, never binary)",
        ));
    }
    let mut out = BTreeMap::new();
    for (idx, raw_line) in text.split('\n').enumerate() {
        let lineno = idx + 1;
        let line = raw_line.trim_end_matches('\r');
        let trimmed_start = line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let Some((key_raw, value)) = line.split_once('=') else {
            return Err(SecretError::new(
                "env_file.malformed",
                format!(
                    "env_file line {lineno}: missing '=' (expected KEY=VALUE; blank lines and \
                     # comments are the only other legal lines)"
                ),
            ));
        };
        if key_raw.chars().any(char::is_whitespace) {
            return Err(SecretError::new(
                "env_file.malformed",
                format!(
                    "env_file line {lineno}: key contains whitespace (keys are verbatim, no \
                     padding): {key_raw:?}"
                ),
            ));
        }
        if key_raw.is_empty() {
            // "=VALUE" — no key to merge (documented skip, review E7 sibling of the empty-ref pin)
            continue;
        }
        if !out.contains_key(key_raw) {
            out.insert(key_raw.to_string(), value.to_string());
        }
    }
    Ok(out)
}

/// Trim trailing newline characters only (CR/LF); never trims other whitespace (§4.4).
fn trim_trailing_newline(s: &str) -> String {
    s.trim_end_matches(|c| c == '\r' || c == '\n').to_string()
}

/// Probe classification for the `waiting_for_secret` channel (review E5): only a genuinely
/// ABSENT ref is `Missing` (a waiting state); containment violations, dangling symlinks and
/// non-regular targets are `Rejected` (ERROR class — `secret_escape` / `env_file_escape` /
/// `*_not_regular` at resolve time) and are NEVER listed as missing/waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefProbe {
    Resolvable,
    Missing,
    Rejected,
}

/// The §4.4 resolver. Holds the canonical secrets root (or `None` when no secrets dir is
/// configured — plain env still resolves, secret/env_file refs are missing) and the conservatively
/// tracked raw secret values collected during resolution.
#[derive(Debug, Clone)]
pub struct SecretResolver {
    root: Option<PathBuf>,
    env_file_roots: Vec<PathBuf>,
    raw_secret_values: Vec<String>,
}

impl SecretResolver {
    /// Open the secrets directory (§4.4). `dir` MUST exist and be a directory. Every entry is
    /// checked for containment (symlink/`..` escapes), regular-file type, mode & 0o077 == 0
    /// (owner-readable; 0400/0600 ok) and the 64 KiB cap — fail closed with `secret_mode` etc.
    /// `declared_name` optionally pre-validates one declared `secret:<name>` reference for
    /// containment (missing files stay resolve-time `missing_secret`, never an open failure).
    pub fn open(dir: &Path, declared_name: Option<&str>) -> R<Self> {
        Self::open_checked(dir, declared_name).map_err(|e| Box::new(e) as Box<dyn std::error::Error>)
    }

    fn open_checked(dir: &Path, declared_name: Option<&str>) -> Result<Self, SecretError> {
        let root = canonical_existing_dir(dir)?;
        scan_secret_dir_entries(&root)?;
        if let Some(name) = declared_name {
            check_declared_name(&root, name)?;
        }
        Ok(SecretResolver {
            root: Some(root.clone()),
            env_file_roots: vec![root],
            raw_secret_values: Vec::new(),
        })
    }

    fn open_optional_checked(secrets_dir: Option<&Path>) -> Result<Self, SecretError> {
        match secrets_dir {
            Some(dir) => Self::open_checked(dir, None),
            None => Ok(SecretResolver {
                root: None,
                env_file_roots: Vec::new(),
                raw_secret_values: Vec::new(),
            }),
        }
    }

    /// Resolve bundle env entries as written:
    /// - `secret:<name>` → secret file content (trailing newline(s) trimmed only), missing ⇒
    ///   refusal (`missing_secret`);
    /// - `env_file:<path>` → parse KEY=VALUE lines (pinned grammar: BOM stripped, NUL/malformed
    ///   lines refused), keys merge into env; the directive carrier key is consumed; explicit
    ///   `secret:` / plain env entries win over env_file values for the same key; missing ⇒
    ///   refusal, escaping path ⇒ `env_file_escape` error;
    /// - plain values pass through untouched.
    ///
    /// TWO env_file directives merge in CARRIER-KEY order (review E6): `desired.env` is a JSON
    /// object and serde_json::Map's default is a BTreeMap, so iteration — and therefore the
    /// env_file load order below — is alphabetical by env KEY, never declaration order. When two
    /// files set the same KEY, the alphabetically-first carrier's file wins (first-wins).
    ///
    /// Every resolved `secret:` and `env_file:` value is recorded for the conservative scrub
    /// set; plain literal values never are. On missing refs (secret or env_file) the returned
    /// error has code `missing_secret` and EVERY `missing` entry is prefixed — `secret:<name>`
    /// or `env_file:<path>` (review E5 unified shape) — sorted and deduped. Escapes are ERROR
    /// class and never ride `missing`.
    pub fn resolve_env(
        &mut self,
        env: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, SecretError> {
        let mut missing: Vec<String> = Vec::new();
        let mut from_files: BTreeMap<String, String> = BTreeMap::new();

        // Pass 1: env_file directives. Merge order (review E6): `env` is a BTreeMap fed from the
        // bundle's desired.env JSON object (serde_json::Map default = BTreeMap), so carriers are
        // visited in ALPHABETICAL KEY order — never declaration order. `entry().or_insert()`
        // therefore gives FIRST-WINS per file key in carrier-key order: with carriers A and B
        // both setting X, A's file wins.
        for (_carrier, value) in env {
            if let Some(path) = value.strip_prefix("env_file:") {
                match self.load_env_file(path) {
                    Ok(map) => {
                        for (k, v) in map {
                            from_files.entry(k).or_insert(v);
                        }
                    }
                    Err(e) if e.code == "missing_secret" => missing.extend(e.missing),
                    Err(e) => return Err(e),
                }
            }
        }

        // Pass 2: explicit env entries — secret: or plain literal win over env_file values for
        // the same key; env_file directives' carrier keys are consumed, not passed literally.
        let mut out: BTreeMap<String, String> = BTreeMap::new();
        for (key, value) in env {
            if let Some(name) = value.strip_prefix("secret:") {
                match self.resolve_secret(name) {
                    Ok(v) => {
                        out.insert(key.clone(), v);
                    }
                    Err(e) if e.code == "missing_secret" => missing.extend(e.missing),
                    Err(e) => return Err(e),
                }
            } else if value.starts_with("env_file:") {
                // directive carrier consumed; file keys are merged below
            } else {
                out.insert(key.clone(), value.clone());
            }
        }
        // Pass 3: env_file keys fill env keys not explicitly defined.
        for (k, v) in from_files {
            if !out.contains_key(&k) {
                out.insert(k, v);
            }
        }

        if !missing.is_empty() {
            missing.sort();
            missing.dedup();
            return Err(SecretError::missing_refs(missing));
        }
        Ok(out)
    }

    /// Conservative scrub set (§4.4 v1): every resolved secret:/env_file: value, deduped,
    /// blank-only excluded, sorted longest-first (same shape the old lib.rs fn returned).
    pub fn secret_values(&self) -> Vec<String> {
        collect_secret_values(&self.raw_secret_values)
    }

    /// `waiting_for_secret` support on an already-open resolver: `missing_secret_refs(&Bundle)`
    /// against this resolver's roots. Lists BOTH kinds — `secret:<name>` and `env_file:<path>`
    /// refs whose file is genuinely ABSENT — prefixed, sorted and deduped (review E5 unified
    /// shape). Containment violations (escapes) and non-regular targets are ERROR class and are
    /// NEVER listed as missing/waiting. T4's supervisor maps a non-empty result to
    /// WaitingForSecret.
    pub fn missing_secret_refs(&self, b: &Bundle) -> Vec<String> {
        self.missing_refs(&desired_env_refs(b))
    }

    /// Pre-check which refs in a bundle env map are genuinely MISSING (no file) against this
    /// resolver's roots; result entries are prefixed `secret:<name>` / `env_file:<path>`
    /// (review E5), sorted and deduped. Escapes, non-regular targets, mode and size violations
    /// are fail-closed RESOLUTION errors, never waiting_for_secret refs, and are not listed.
    pub fn missing_refs(&self, env: &BTreeMap<String, String>) -> Vec<String> {
        let mut out = Vec::new();
        for value in env.values() {
            if let Some(name) = value.strip_prefix("secret:") {
                if self.probe_secret(name) == RefProbe::Missing {
                    out.push(format!("secret:{name}"));
                }
            } else if let Some(path) = value.strip_prefix("env_file:") {
                if self.probe_env_file(path) == RefProbe::Missing {
                    out.push(format!("env_file:{path}"));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn probe_secret(&self, name: &str) -> RefProbe {
        // lexical violations (empty / .. / absolute) are ERROR class regardless of any root
        if check_secret_ref_lexical(name).is_err() {
            return RefProbe::Rejected;
        }
        let Some(root) = &self.root else {
            // no secrets root configured: the ref can never resolve — a waiting state, not an error
            return RefProbe::Missing;
        };
        let candidate = root.join(name);
        let Ok(sym) = fs::symlink_metadata(&candidate) else {
            return RefProbe::Missing;
        };
        if sym.is_dir() {
            // a directory at the secret name is a hard error (secret_not_regular), not waiting
            return RefProbe::Rejected;
        }
        match fs::canonicalize(&candidate) {
            Ok(canon) if canon != *root && canon.starts_with(root) => {
                if fs::metadata(&canon).map(|m| m.is_file()).unwrap_or(false) {
                    RefProbe::Resolvable
                } else {
                    RefProbe::Rejected
                }
            }
            // dangling symlink / escape / canonicalization failure — ERROR class, never waiting
            _ => RefProbe::Rejected,
        }
    }

    fn probe_env_file(&self, ref_path: &str) -> RefProbe {
        // lexical violations (empty / ..) are ERROR class regardless of any root
        if ref_path.is_empty()
            || Path::new(ref_path)
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return RefProbe::Rejected;
        }
        match self.locate_env_file(ref_path) {
            Ok(Some(_)) => RefProbe::Resolvable,
            Ok(None) => RefProbe::Missing,
            // escape / non-regular / size violation — ERROR class, never waiting
            Err(_) => RefProbe::Rejected,
        }
    }

    fn resolve_secret(&mut self, name: &str) -> Result<String, SecretError> {
        let Some(root) = self.root.clone() else {
            return Err(missing_secret_name(name));
        };
        check_secret_ref_lexical(name)?;
        let candidate = root.join(name);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(missing_secret_name(name));
            }
            Err(e) => {
                return Err(SecretError::new(
                    "secret_read",
                    format!("stat secret {}: {e}", candidate.display()),
                ));
            }
        }
        // resolve-time containment (catches symlinks created after open)
        let canon = canonical_under(&candidate, &root, "secret_escape", "secret reference")?;
        // fd-based gated read (review M14): O_NOFOLLOW open → fstat the fd (regular + pinned
        // mode matrix + size) → capped read from the SAME fd. The stat→read swap race is
        // mitigated, not unit-testable; the 64 KiB+1 cap bounds it.
        let bytes = read_gated_file(&canon, GatedFile::Secret)?;
        let text = String::from_utf8(bytes).map_err(|e| {
            SecretError::new(
                "secret_utf8",
                format!("secret {} is not UTF-8: {e}", canon.display()),
            )
        })?;
        let value = trim_trailing_newline(&text);
        // conservative scrub set: every resolved secret value enters it
        self.raw_secret_values.push(value.clone());
        Ok(value)
    }

    /// Locate an `env_file:<path>` reference under the declared roots, enforcing containment.
    /// Ok(None) = not found (missing ref, refusal at resolve); Err = escape violation. The
    /// regular/mode/size gates are NOT checked here (review M14): they run on the OPEN fd in
    /// `read_gated_file`, so no path-based stat sits between open and read.
    fn locate_env_file(&self, ref_path: &str) -> Result<Option<PathBuf>, SecretError> {
        if self.env_file_roots.is_empty() {
            return Ok(None);
        }
        if ref_path.is_empty() {
            return Err(SecretError::escape(
                "env_file_escape",
                "empty env_file path",
            ));
        }
        let p = Path::new(ref_path);
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(SecretError::escape(
                "env_file_escape",
                format!("env_file path {ref_path:?} escapes declared roots (.. refused)"),
            ));
        }
        let candidates: Vec<PathBuf> = if p.is_absolute() {
            vec![p.to_path_buf()]
        } else {
            self.env_file_roots.iter().map(|r| r.join(ref_path)).collect()
        };
        let mut existing = None;
        for c in candidates {
            if fs::symlink_metadata(&c).is_ok() {
                existing = Some(c);
                break;
            }
        }
        let Some(candidate) = existing else {
            return Ok(None);
        };
        let canon = fs::canonicalize(&candidate).map_err(|e| {
            SecretError::escape(
                "env_file_escape",
                format!("env_file {} cannot be canonicalized: {e}", candidate.display()),
            )
        })?;
        let contained = self
            .env_file_roots
            .iter()
            .any(|r| canon != *r && canon.starts_with(r));
        if !contained {
            return Err(SecretError::escape(
                "env_file_escape",
                format!(
                    "env_file {} escapes declared roots (symlink or ..): resolves to {}",
                    candidate.display(),
                    canon.display()
                ),
            ));
        }
        Ok(Some(canon))
    }

    fn load_env_file(&mut self, ref_path: &str) -> Result<BTreeMap<String, String>, SecretError> {
        let Some(canon) = self.locate_env_file(ref_path)? else {
            return Err(missing_env_file_ref(ref_path));
        };
        // fd-based gated read (review M14): O_NOFOLLOW open → fstat the fd (regular + size;
        // env_file carries no mode gate) → capped read from the SAME fd. The race is mitigated,
        // not unit-testable; the 64 KiB+1 cap bounds ingestion either way.
        let bytes = read_gated_file(&canon, GatedFile::EnvFile)?;
        let text = String::from_utf8(bytes).map_err(|e| {
            SecretError::new("env_file_utf8", format!("env_file {} is not UTF-8: {e}", canon.display()))
        })?;
        // pinned grammar (review M13/W3): BOM stripped on read, NUL/malformed lines refused
        let parsed = parse_env_file(&text)?;
        // conservative scrub rule: EVERY env_file resolved value enters the scrub set
        for v in parsed.values() {
            self.raw_secret_values.push(v.clone());
        }
        Ok(parsed)
    }
}

/// Convenience entry point for the run path (single-source resolution): builds the resolver
/// (requires the secrets dir to exist when provided, enforcing containment + mode gate), resolves
/// the env refs, and returns both the resolved env map and the conservative scrub set.
pub fn resolve_env(
    env: &BTreeMap<String, String>,
    secrets_dir: Option<&Path>,
) -> Result<(BTreeMap<String, String>, Vec<String>), SecretError> {
    let mut resolver = SecretResolver::open_optional_checked(secrets_dir)?;
    let out = resolver.resolve_env(env)?;
    let values = resolver.secret_values();
    Ok((out, values))
}

/// Extract env references as written from a bundle's `desired.env` (same scalar coercion the
/// renderer uses for `env_refs`).
fn desired_env_refs(b: &Bundle) -> BTreeMap<String, String> {
    let mut refs = BTreeMap::new();
    let Some(obj) = b.desired.get("env").and_then(|e| e.as_object()) else {
        return refs;
    };
    for (k, v) in obj {
        let s = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Null => String::new(),
            _ => continue,
        };
        refs.insert(k.clone(), s);
    }
    refs
}

fn probe_resolver(secrets_dir: Option<&Path>) -> SecretResolver {
    let root = secrets_dir.map(|d| fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()));
    let env_file_roots: Vec<PathBuf> = root.iter().cloned().collect();
    SecretResolver {
        root,
        env_file_roots,
        raw_secret_values: Vec::new(),
    }
}

/// `waiting_for_secret` support (library-level, no daemon) without requiring an open resolver:
/// probes the bundle env refs against the secrets root and lists both kinds — `secret:<name>`
/// refs with no resolvable file (+ escaping symlink/`..`) and `env_file:<path>` paths
/// missing/escaping. Prefixed entries (`secret:...`, `env_file:...`), sorted and deduped; T4's
/// supervisor maps a non-empty result to `BridgeState::WaitingForSecret` (§4.4 boot policy:
/// missing secret is a refusal/waited state, never a crash loop). `secrets_dir: None` means no
/// root is configured → every ref is unresolvable. An already-open resolver offers the same
/// one-argument shape as `SecretResolver::missing_secret_refs(&Bundle)`.
pub fn missing_secret_refs(b: &Bundle, secrets_dir: Option<&Path>) -> Vec<String> {
    let refs = desired_env_refs(b);
    probe_resolver(secrets_dir).missing_refs(&refs)
}

// ---------------------------------------------------------------- scrub trio (§4.4, moved here)

/// §4.4: replace every occurrence of a resolved secret value with `[redacted]` — the same
/// marker as the §7 redact contract. Single left-to-right pass, longest secret first, so a
/// shorter secret can neither partially rewrite a longer one nor re-scan an inserted marker.
/// Empty/whitespace-only secrets never enter the set (see `collect_secret_values`).
pub(crate) fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    if secrets.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(s) = secrets.iter().find(|s| rest.starts_with(s.as_str())) {
            out.push_str("[redacted]");
            i += s.len();
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Scrub derived text values (`fields` strings, nested containers if any) in place.
pub(crate) fn scrub_json_text(v: &mut serde_json::Value, secrets: &[String]) {
    match v {
        serde_json::Value::String(s) => *s = scrub_secrets(s, secrets),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| scrub_json_text(x, secrets)),
        serde_json::Value::Object(m) => m.values_mut().for_each(|x| scrub_json_text(x, secrets)),
        _ => {}
    }
}

/// Collect the conservative scrub set from raw resolved secret/env_file values: empty or
/// whitespace-only values are ignored (scrubbing on an empty needle would corrupt every line);
/// values are deduped and sorted longest-first for a deterministic, single-pass scrub.
pub fn collect_secret_values(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in raw {
        if value.trim().is_empty() {
            continue;
        }
        if !out.contains(value) {
            out.push(value.clone());
        }
    }
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{valid_bundle, TempDir};
    use serde_json::json;
    use std::os::unix::fs::symlink;

    fn write_with_mode(path: &Path, content: &str, mode: u32) {
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn secret_err(e: Box<dyn std::error::Error>) -> SecretError {
        match e.downcast::<SecretError>() {
            Ok(b) => *b,
            Err(other) => panic!("expected SecretError, got {other}"),
        }
    }

    fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn open_requires_existing_directory() {
        let tmp = TempDir::new("sec-dir");
        let missing = tmp.path().join("no-such-secrets");
        let e = secret_err(SecretResolver::open(&missing, None).unwrap_err());
        assert_eq!(e.code(), "secret_dir_missing");
        assert!(e.to_string().contains("must exist"), "{e}");

        let not_dir = tmp.path().join("plain-file");
        write_with_mode(&not_dir, "x", 0o400);
        let e = secret_err(SecretResolver::open(&not_dir, None).unwrap_err());
        assert_eq!(e.code(), "secret_dir_missing");
        assert!(e.to_string().contains("not a directory"), "{e}");
    }

    #[test]
    fn mode_gate_requires_group_other_clear_at_open_and_resolve() {
        let tmp = TempDir::new("sec-mode");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("demo_key");
        write_with_mode(&file, "value", 0o644);
        let e = secret_err(SecretResolver::open(&dir, None).unwrap_err());
        assert_eq!(e.code(), "secret_mode", "0644 must fail closed as secret_mode: {e}");
        assert!(e.to_string().contains("0644") && e.to_string().contains("0o077"), "{e}");

        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(SecretResolver::open(&dir, None).is_ok(), "0400 accepted");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(SecretResolver::open(&dir, None).is_ok(), "0600 accepted");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o440)).unwrap();
        assert_eq!(
            secret_err(SecretResolver::open(&dir, None).unwrap_err()).code(),
            "secret_mode",
            "group read bit must fail"
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o200)).unwrap();
        assert_eq!(
            secret_err(SecretResolver::open(&dir, None).unwrap_err()).code(),
            "secret_mode",
            "owner-unreadable must fail"
        );

        // fail closed again at resolve time if the mode regresses after open
        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        let mut r = SecretResolver::open(&dir, None).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let e = r.resolve_env(&env_map(&[("API_KEY", "secret:demo_key")])).unwrap_err();
        assert_eq!(e.code(), "secret_mode", "{e}");
    }

    #[test]
    fn open_rejects_non_regular_entries_and_enforces_size_cap() {
        let tmp = TempDir::new("sec-size");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(dir.join("subdir")).unwrap();
        let e = secret_err(SecretResolver::open(&dir, None).unwrap_err());
        assert_eq!(e.code(), "secret_not_regular", "subdirectory entry must fail closed: {e}");

        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let big = "x".repeat(MAX_SECRET_BYTES + 1);
        write_with_mode(&dir.join("big"), &big, 0o400);
        let e = secret_err(SecretResolver::open(&dir, None).unwrap_err());
        assert_eq!(e.code(), "secret_size");
        assert!(e.to_string().contains("65537"), "{e}");

        // boundary: exactly 64 KiB is accepted
        let exact = "x".repeat(MAX_SECRET_BYTES);
        write_with_mode(&dir.join("big"), &exact, 0o400);
        assert!(SecretResolver::open(&dir, None).is_ok(), "exactly 64 KiB accepted");
    }

    #[test]
    fn open_rejects_symlink_escape_and_traversal_declared_names() {
        let tmp = TempDir::new("sec-open-escape");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("valid_key"), "ok", 0o400);
        let outside = tmp.path().join("outside_secret");
        write_with_mode(&outside, "outside", 0o400);

        assert!(SecretResolver::open(&dir, Some("valid_key")).is_ok());
        // declared name missing is not an open failure (resolve-time waiting_for_secret)
        assert!(SecretResolver::open(&dir, Some("not_yet_mounted")).is_ok());
        assert_eq!(
            secret_err(SecretResolver::open(&dir, Some("../outside")).unwrap_err()).code(),
            "secret_escape"
        );
        assert_eq!(
            secret_err(SecretResolver::open(&dir, Some("/etc/passwd")).unwrap_err()).code(),
            "secret_escape"
        );

        // symlink entry escaping the root is rejected by the open scan
        symlink(&outside, dir.join("escape_link")).unwrap();
        let e = secret_err(SecretResolver::open(&dir, None).unwrap_err());
        assert_eq!(e.code(), "secret_escape");
        assert!(e.to_string().contains("escapes root"), "{e}");
        assert_eq!(
            secret_err(SecretResolver::open(&dir, Some("escape_link")).unwrap_err()).code(),
            "secret_escape"
        );
    }

    #[test]
    fn resolve_env_resolves_secret_and_env_file_with_precedence_and_verbatim_rules() {
        let tmp = TempDir::new("sec-resolve");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("api_key"), "secret-value\n", 0o400);
        write_with_mode(&dir.join("padded"), "  keep spaces  \n", 0o600);
        write_with_mode(
            &dir.join("probe.env"),
            "# comment line\n\nFIRST=first value  \r\nFIRST=second value\nDUP=dup one\nCR=carriage\r\nEMPTY=\nPLAIN=plain-from-file\nAPI_KEY=from-file\n",
            0o600,
        );

        let mut r = SecretResolver::open(&dir, None).unwrap();
        let env = env_map(&[
            ("API_KEY", "secret:api_key"),
            ("PADDED", "secret:padded"),
            ("PLAIN", "plain-literal"),
            ("ENV_FILE_REF", "env_file:probe.env"),
            ("COMMENT_ONLY", "#not-a-ref"), // plain literal passes through
        ]);
        let resolved = r.resolve_env(&env).unwrap();

        // secret trailing-newline-only trim; trailing spaces inside value preserved
        assert_eq!(resolved["API_KEY"], "secret-value", "secret beats env_file API_KEY=from-file");
        assert_eq!(resolved["PADDED"], "  keep spaces  ");
        // explicit plain literal entry beats env_file PLAIN (documented precedence)
        assert_eq!(resolved["PLAIN"], "plain-literal", "explicit env entry wins over env_file key");
        // env_file key merge rules: comment/blank skipped, first wins, \r\n only trimmed,
        // trailing spaces kept verbatim
        assert_eq!(resolved["FIRST"], "first value  ", "first occurrence wins and trailing spaces survive");
        assert_eq!(resolved["DUP"], "dup one");
        assert_eq!(resolved["CR"], "carriage");
        assert_eq!(resolved["EMPTY"], "");
        // directive carrier key is consumed, not passed literally
        assert!(!resolved.contains_key("ENV_FILE_REF"), "env_file carrier key must not leak to env: {resolved:?}");
        assert_eq!(resolved["COMMENT_ONLY"], "#not-a-ref", "plain literals pass through untouched");

        // conservative scrub set: secret values + EVERY env_file resolved value, even overridden
        let vals = r.secret_values();
        for needle in [
            "secret-value",
            "  keep spaces  ",
            "first value  ",
            "dup one",
            "carriage",
            "plain-from-file",
            "from-file",
        ] {
            assert!(vals.contains(&needle.to_string()), "scrub set missing {needle:?}: {vals:?}");
        }
        assert!(!vals.contains(&"plain-literal".to_string()), "plain literal must never enter scrub set");
        assert!(!vals.contains(&"second value".to_string()), "losing duplicate line not resolved");
        assert!(!vals.iter().any(|v| v.trim().is_empty()), "blank value must not enter scrub set");
        // S12 (tests review): the old `assert_eq!(vals, collect_secret_values(&vals))` compared
        // the set against a normalization of ITSELF — a tautology that would pass even if
        // collect_secret_values were the identity. Pinned instead: the EXACT expected vector
        // (longest-first, then lexicographic; blanks dropped; deduped).
        assert_eq!(
            vals,
            vec![
                "  keep spaces  ".to_string(),
                "plain-from-file".to_string(),
                "first value  ".to_string(),
                "secret-value".to_string(),
                "from-file".to_string(),
                "carriage".to_string(),
                "dup one".to_string(),
            ],
            "explicit expected scrub-set vector (S12: no self-comparison)"
        );
        for pair in vals.windows(2) {
            assert!(pair[0].len() >= pair[1].len(), "not longest-first: {vals:?}");
        }
    }

    #[test]
    fn resolve_env_missing_refs_are_refusal_with_both_kinds() {
        let tmp = TempDir::new("sec-missing");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("present_key"), "v", 0o400);

        let mut r = SecretResolver::open(&dir, None).unwrap();
        let e = r
            .resolve_env(&env_map(&[
                ("SECRET_OK", "secret:present_key"),
                ("SECRET_MISS", "secret:absent_key"),
                ("ENV_MISS", "env_file:absent.env"),
            ]))
            .unwrap_err();
        assert_eq!(e.code(), "missing_secret");
        // E5 unified shape: EVERY missing entry is prefixed (secret:<name> / env_file:<path>),
        // sorted and deduped — in the error type AND (via run_bridge) in status.json.
        assert_eq!(
            e.missing,
            vec!["env_file:absent.env".to_string(), "secret:absent_key".to_string()]
        );
        assert_eq!(
            e.to_string(),
            "missing_secret: env_file:absent.env,secret:absent_key"
        );

        // free wrapper has the same refusal and no partial env result
        let e = resolve_env(&env_map(&[("API_KEY", "secret:absent_key")]), Some(&dir)).unwrap_err();
        assert_eq!(e.code(), "missing_secret");
        assert_eq!(e.missing, vec!["secret:absent_key".to_string()]);

        // None secrets dir: plain env still resolves; secret refs are missing (legacy behavior)
        let e = resolve_env(&env_map(&[("API_KEY", "secret:absent_key")]), None).unwrap_err();
        assert_eq!(e.code(), "missing_secret");
        let (env, vals) = resolve_env(&env_map(&[("PLAIN", "literal"), ("B", "two")]), None).unwrap();
        assert_eq!(env["PLAIN"], "literal");
        assert_eq!(env["B"], "two");
        assert!(vals.is_empty(), "plain literals never enter scrub set: {vals:?}");
    }

    #[test]
    fn conservative_scrub_set_and_scrub_helpers_cover_moved_trio() {
        // values sorted longest-first, deduped, blanks dropped
        let raw = vec![
            "bc".to_string(),
            "abcdef".to_string(),
            "abc".to_string(),
            "  ".to_string(),
            "".to_string(),
            "abcdef".to_string(),
            "bc".to_string(),
        ];
        let vals = collect_secret_values(&raw);
        assert_eq!(vals, vec!["abcdef".to_string(), "abc".to_string(), "bc".to_string()]);
        // single pass, longest first: no partial rewrite, inserted markers never rescanned
        assert_eq!(
            scrub_secrets("xxabcdefyy abc bc bcbc", &vals),
            "xx[redacted]yy [redacted] [redacted] [redacted][redacted]"
        );
        assert_eq!(scrub_secrets("nothing here", &[]), "nothing here");

        // fields/nested containers scrubbed in place
        let mut v = json!({"a": "has abc inside", "b": ["abcdef", 7, {"c": "bc"}]});
        scrub_json_text(&mut v, &vals);
        assert_eq!(v["a"], "has [redacted] inside");
        assert_eq!(v["b"][0], "[redacted]");
        assert_eq!(v["b"][1], 7);
        assert_eq!(v["b"][2]["c"], "[redacted]");
    }

    #[test]
    fn env_file_containment_refuses_traversal_absolute_outside_and_symlink_escape() {
        let tmp = TempDir::new("sec-env-escape");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("good.env"), "KEY=ok\n", 0o600);
        let outside = tmp.path().join("outside.env");
        write_with_mode(&outside, "KEY=outside\n", 0o600);

        let mut r = SecretResolver::open(&dir, None).unwrap();
        assert_eq!(r.resolve_env(&env_map(&[("E", "env_file:good.env")])).unwrap()["KEY"], "ok");

        let e = r.resolve_env(&env_map(&[("E", "env_file:../outside.env")])).unwrap_err();
        assert_eq!(e.code(), "env_file_escape", "{e}");
        let e = r
            .resolve_env(&env_map(&[("E", format!("env_file:{}", outside.display()).as_str())]))
            .unwrap_err();
        assert_eq!(e.code(), "env_file_escape", "absolute path outside roots refused: {e}");

        // symlink created after open escaping the root is refused at resolution
        symlink(&outside, dir.join("evil.env")).unwrap();
        let e = r.resolve_env(&env_map(&[("E", "env_file:evil.env")])).unwrap_err();
        assert_eq!(e.code(), "env_file_escape", "{e}");
    }

    #[test]
    fn secret_ref_containment_refuses_symlink_escape_and_dotdot_refs() {
        let tmp = TempDir::new("sec-ref-escape");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("good"), "v", 0o400);
        let outside = tmp.path().join("outside_secret");
        write_with_mode(&outside, "outside", 0o400);

        let mut r = SecretResolver::open(&dir, None).unwrap();
        let e = r.resolve_env(&env_map(&[("S", "secret:../outside_secret")])).unwrap_err();
        assert_eq!(e.code(), "secret_escape", "{e}");
        let e = r.resolve_env(&env_map(&[("S", "secret:/etc/passwd")])).unwrap_err();
        assert_eq!(e.code(), "secret_escape", "{e}");

        // symlink planted after open targeting /etc/passwd-like outside file is refused
        symlink(&outside, dir.join("link")).unwrap();
        let e = r.resolve_env(&env_map(&[("S", "secret:link")])).unwrap_err();
        assert_eq!(e.code(), "secret_escape", "{e}");
        assert!(e.to_string().contains("symlink or .."), "{e}");
        // and a fresh open fails closed on the escaping entry
        assert_eq!(
            secret_err(SecretResolver::open(&dir, None).unwrap_err()).code(),
            "secret_escape"
        );
    }

    #[test]
    fn missing_secret_refs_lists_both_secret_and_env_file_kinds() {
        let tmp = TempDir::new("sec-missing-refs");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("present_key"), "v", 0o400);
        write_with_mode(&dir.join("present.env"), "K=V\n", 0o600);

        let mut b = valid_bundle();
        b.bridge = "refs-bridge".into();
        b.desired["env"] = json!({
            "OK_SECRET": "secret:present_key",
            "OK_ENV": "env_file:present.env",
            "MISS_SECRET": "secret:absent_key",
            "MISS_ENV": "env_file:absent.env",
            "ESCAPED": "secret:../outside",
            "PLAIN": "literal"
        });

        let got = missing_secret_refs(&b, Some(&dir));
        // E5 unified shape: both kinds listed, prefixed, sorted — but containment violations
        // (escapes) are ERROR class and NEVER ride the missing/waiting list; resolvable refs
        // and plain literals are absent too.
        assert_eq!(
            got,
            vec![
                "env_file:absent.env".to_string(),
                "secret:absent_key".to_string(),
            ],
            "both kinds listed, prefixed, sorted; escapes are errors (not waiting), resolvable \n             refs and plain literals absent"
        );
        // no root configured: every NON-escape ref is unresolvable (waiting), both kinds still;
        // the lexical escape stays ERROR class even without a root
        let all = missing_secret_refs(&b, None);
        assert_eq!(
            all,
            vec![
                "env_file:absent.env".to_string(),
                "env_file:present.env".to_string(),
                "secret:absent_key".to_string(),
                "secret:present_key".to_string(),
            ]
        );
        // resolver-level helpers agree: probe helper and the &Bundle method on an open resolver
        let r = probe_resolver(Some(&dir));
        assert_eq!(r.missing_refs(&desired_env_refs(&b)), got);
        assert_eq!(r.missing_secret_refs(&b), got);
    }

    #[test]
    fn invalid_utf8_and_env_file_size_fail_closed() {
        let tmp = TempDir::new("sec-bad");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        let bad_utf8 = dir.join("bad_utf8");
        fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).unwrap();
        fs::set_permissions(&bad_utf8, fs::Permissions::from_mode(0o400)).unwrap();
        let mut r = SecretResolver::open(&dir, None).unwrap();
        let e = r.resolve_env(&env_map(&[("S", "secret:bad_utf8")])).unwrap_err();
        assert_eq!(e.code(), "secret_utf8");

        let big_env = "K=".to_string() + &"x".repeat(MAX_SECRET_BYTES);
        write_with_mode(&dir.join("big.env"), &big_env, 0o600);
        let e = r.resolve_env(&env_map(&[("E", "env_file:big.env")])).unwrap_err();
        assert_eq!(e.code(), "env_file_size");
    }

    /// E1 (review M13/W3): the env_file grammar, table-driven per case — BOM stripped on read,
    /// NUL anywhere rejected, lines without '=' and whitespace-in-key rejected WITH line number,
    /// last line without trailing newline accepted, '=' inside a value kept verbatim.
    #[test]
    fn env_file_grammar_table_pins_bom_nul_and_malformed_lines() {
        // (name, file body, expected)
        let cases: Vec<(
            &str,
            &str,
            Result<Vec<(&str, &str)>, (&str, Option<usize>)>,
        )> = vec![
            (
                "plain",
                "KEY=value\n",
                Ok(vec![("KEY", "value")]),
            ),
            (
                "leading BOM stripped, first key intact",
                "\u{feff}KEY=value\n",
                Ok(vec![("KEY", "value")]),
            ),
            (
                "NUL in key rejects",
                "KEY\u{0000}=value\n",
                Err(("env_file.nul", None)),
            ),
            (
                "NUL in value rejects",
                "KEY=a\u{0000}b\n",
                Err(("env_file.nul", None)),
            ),
            (
                "line without '=' rejects with line number",
                "just-a-value\n",
                Err(("env_file.malformed", Some(1))),
            ),
            (
                "malformed line number is 1-based over the whole file",
                "A=1\nBROKEN LINE\nC=3\n",
                Err(("env_file.malformed", Some(2))),
            ),
            (
                "trailing whitespace in key rejects",
                "KEY =value\n",
                Err(("env_file.malformed", Some(1))),
            ),
            (
                "leading whitespace in key rejects",
                "  KEY=value\n",
                Err(("env_file.malformed", Some(1))),
            ),
            (
                "tab inside key rejects",
                "KE\tY=value\n",
                Err(("env_file.malformed", Some(1))),
            ),
            (
                "value containing '=' kept verbatim",
                "KEY=a=b=c\n",
                Ok(vec![("KEY", "a=b=c")]),
            ),
            (
                "last line without trailing newline accepted",
                "KEY=value",
                Ok(vec![("KEY", "value")]),
            ),
            (
                "CRLF line ending, value verbatim",
                "KEY=value\r\n",
                Ok(vec![("KEY", "value")]),
            ),
            (
                "comments and blank lines skipped",
                "# comment\n\n   \nA=1\n",
                Ok(vec![("A", "1")]),
            ),
            (
                "first occurrence of a key wins",
                "A=1\nA=2\n",
                Ok(vec![("A", "1")]),
            ),
            (
                "empty key skipped (no key to merge)",
                "=value\nA=1\n",
                Ok(vec![("A", "1")]),
            ),
            (
                "trailing spaces in value survive",
                "KEY=value with trailing  \n",
                Ok(vec![("KEY", "value with trailing  ")]),
            ),
            (
                "BOM + malformed line still reports the line number",
                "\u{feff}A=1\nBROKEN\n",
                Err(("env_file.malformed", Some(2))),
            ),
        ];
        for (name, body, want) in cases {
            let got = parse_env_file(body);
            match (&want, &got) {
                (Ok(want_pairs), Ok(got_map)) => {
                    let want: BTreeMap<String, String> = want_pairs
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect();
                    assert_eq!(got_map, &want, "case {name:?}");
                }
                (Err((want_code, want_line)), Err(got_err)) => {
                    assert_eq!(got_err.code(), *want_code, "case {name:?}: wrong code");
                    if let Some(line) = want_line {
                        assert!(
                            got_err.message.contains(&format!("line {line}")),
                            "case {name:?}: message must name line {line}: {}",
                            got_err.message
                        );
                    }
                }
                (Ok(_), Err(e)) => panic!("case {name:?}: unexpected error {e}"),
                (Err(_), Ok(m)) => panic!("case {name:?}: unexpected ok {m:?}"),
            }
        }
        // the malformed/NUL errors ride through load_env_file unchanged (resolve channel)
        let tmp = TempDir::new("sec-grammar-e2e");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("nul.env"), "A=1\u{0000}\n", 0o600);
        write_with_mode(&dir.join("bad.env"), "A=1\nOOPS\n", 0o600);
        let mut r = SecretResolver::open(&dir, None).unwrap();
        assert_eq!(
            r.resolve_env(&env_map(&[("E", "env_file:nul.env")])).unwrap_err().code(),
            "env_file.nul"
        );
        let e = r.resolve_env(&env_map(&[("E", "env_file:bad.env")])).unwrap_err();
        assert_eq!(e.code(), "env_file.malformed");
        assert!(e.message.contains("line 2"), "{}", e.message);
    }

    /// E2 (review M13): K8s projected-volume layout — dot-named entries (`..data` symlink,
    /// `..2024_01_01_00_00_00` timestamp dir) are skipped by the scan; the referenced secret is
    /// a symlink THROUGH `..data` into the payload; resolution succeeds and the mode gate still
    /// applies to the referenced file wherever it resolves.
    #[test]
    fn k8s_projected_volume_layout_resolves_with_mode_gate_still_applying() {
        let tmp = TempDir::new("sec-k8s");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        // projected volume: the real payload lives in a timestamp dir; ..data symlinks to it;
        // the referenced name is a symlink through ..data into the payload.
        let ts_dir = dir.join("..2024_01_01_00_00_00");
        fs::create_dir_all(&ts_dir).unwrap();
        let payload = ts_dir.join("api_key");
        write_with_mode(&payload, "k8s-resolved-value", 0o400);
        symlink(&ts_dir, dir.join("..data")).unwrap();
        symlink(&dir.join("..data/api_key"), dir.join("api_key")).unwrap();

        // open: the dot-named volume internals are skipped; the non-dot referenced entry gets
        // the full fail-closed scan (canonical containment resolves it THROUGH ..data, still
        // under the root; regular; 0400; size).
        let mut r = SecretResolver::open(&dir, Some("api_key")).unwrap();
        let resolved = r.resolve_env(&env_map(&[("API_KEY", "secret:api_key")])).unwrap();
        assert_eq!(resolved["API_KEY"], "k8s-resolved-value");

        // the mode gate STILL applies to the referenced file through the volume layout:
        // payload 0644 ⇒ fail closed at resolve (and a fresh open fails the scan too)
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o644)).unwrap();
        let e = r.resolve_env(&env_map(&[("API_KEY", "secret:api_key")])).unwrap_err();
        assert_eq!(e.code(), "secret_mode", "{e}");
        assert_eq!(
            secret_err(SecretResolver::open(&dir, None).unwrap_err()).code(),
            "secret_mode",
            "fresh open must fail closed on the 0644 payload through the volume"
        );
    }

    /// E3 (review M13/M15): the PINNED §4.4 mode matrix as one consolidated table — accept
    /// exactly the 0400/0600 class; reject group-readable, exec, specials and write-only.
    #[test]
    fn mode_matrix_consolidated_table_pins_the_0400_0600_class() {
        let tmp = TempDir::new("sec-mode-matrix");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("matrix_key");
        // (mode, accepted)
        let cases: Vec<(u32, bool)> = vec![
            (0o400, true),  // owner read-only — the canonical secret mode
            (0o600, true),  // owner read+write
            (0o040, false), // group-readable — owner-only per §4.4 ⇒ REJECT
            (0o044, false), // group+other read/write ⇒ REJECT
            (0o004, false), // other-readable ⇒ REJECT
            (0o200, false), // owner write-only, unreadable ⇒ REJECT
            (0o100, false), // owner exec ⇒ REJECT (no exec bits)
            (0o700, false), // owner rwx ⇒ REJECT (exec bits)
            (0o707, false), // group/other rwx ⇒ REJECT
            (0o4600, false), // setuid + rw ⇒ REJECT (specials)
            (0o2600, false), // setgid + rw ⇒ REJECT (specials)
            (0o1600, false), // sticky + rw ⇒ REJECT (specials)
            (0o644, false), // the classic leak ⇒ REJECT
            (0o440, false), // group-readable ⇒ REJECT
        ];
        for &(mode, accept) in &cases {
            write_with_mode(&file, "value", mode);
            let res = SecretResolver::open(&dir, None);
            if accept {
                assert!(res.is_ok(), "mode {mode:04o} must be accepted");
                assert!(secret_mode_ok(mode), "secret_mode_ok({mode:04o}) must be true");
            } else {
                let e = secret_err(res.unwrap_err());
                assert_eq!(
                    e.code(),
                    "secret_mode",
                    "mode {mode:04o} must fail closed as secret_mode: {e}"
                );
                assert!(!secret_mode_ok(mode), "secret_mode_ok({mode:04o}) must be false");
            }
        }
        // the single-rule formulation of the pin, asserted per exact mode
        assert_eq!(
            cases.iter().filter(|(_, a)| *a).count(),
            2,
            "the accepted set is exactly {{0400, 0600}}"
        );
    }

    /// E4 (review M14): fd-based gated read — a file grown between the fstat gate and the read
    /// can never ingest more than 64 KiB + 1 bytes, and the capped read fails closed. (The race
    /// window itself is not unit-testable; growing the file before the read is the simulation.)
    #[test]
    fn fd_read_is_capped_at_64kib_plus_one_even_if_file_grows_after_gate() {
        let tmp = TempDir::new("sec-growth");
        let path = tmp.path().join("growing.env");
        // exactly at the cap: passes the fstat size gate
        write_with_mode(&path, &"x".repeat(MAX_SECRET_BYTES), 0o600);
        let file = open_nofollow(&path, GatedFile::EnvFile).unwrap();
        gate_opened_fd(&file, &path, GatedFile::EnvFile).unwrap();
        // grow the file on disk (same inode) — simulates growth between fstat and read
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all("y".repeat(40 * 1024).as_bytes()).unwrap();
            f.flush().unwrap();
        }
        // the capped read never ingests more than 64 KiB + 1 bytes and fails the size gate closed
        let e = read_capped_fd(&file, &path, GatedFile::EnvFile).unwrap_err();
        assert_eq!(e.code(), "env_file_size", "{e}");
        assert!(
            e.message.contains(&MAX_SECRET_BYTES.to_string()),
            "message must name the cap: {}",
            e.message
        );
        // a file BELOW the cap reads fine from the same fd path
        let small = tmp.path().join("small.env");
        write_with_mode(&small, "K=V\n", 0o600);
        let bytes = read_gated_file(&small, GatedFile::EnvFile).unwrap();
        assert_eq!(bytes, b"K=V\n");

        // end-to-end: a secret at exactly the cap resolves; the same file grown on disk fails
        // closed at resolve (the fstat gate catches the growth before any read)
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        let sp = dir.join("cap_key");
        write_with_mode(&sp, &"x".repeat(MAX_SECRET_BYTES), 0o400);
        let mut r = SecretResolver::open(&dir, None).unwrap();
        assert!(
            r.resolve_env(&env_map(&[("S", "secret:cap_key")])).is_ok(),
            "exactly-64-KiB secret must resolve"
        );
        {
            // grow on disk (the 0400 gate file needs a write mode to append; the size gate —
            // not the mode — is what this simulates hitting)
            fs::set_permissions(&sp, fs::Permissions::from_mode(0o600)).unwrap();
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&sp).unwrap();
            f.write_all("z".repeat(1024).as_bytes()).unwrap();
            f.flush().unwrap();
        }
        let e = r.resolve_env(&env_map(&[("S", "secret:cap_key")])).unwrap_err();
        assert_eq!(e.code(), "secret_size", "{e}");
    }

    /// E6 (review): two env_file directives merge in CARRIER-KEY order (desired.env is a JSON
    /// object; serde_json::Map default = BTreeMap ⇒ alphabetical by env KEY, never declaration
    /// order). When two files set the same KEY, the alphabetically-first carrier's file wins.
    #[test]
    fn two_env_file_directives_merge_in_carrier_key_order_first_wins() {
        let tmp = TempDir::new("sec-two-envfiles");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        write_with_mode(&dir.join("a.env"), "X=from-a\nY=only-a\n", 0o600);
        write_with_mode(&dir.join("b.env"), "X=from-b\n", 0o600);
        let mut r = SecretResolver::open(&dir, None).unwrap();
        let resolved = r
            .resolve_env(&env_map(&[("A", "env_file:a.env"), ("B", "env_file:b.env")]))
            .unwrap();
        assert_eq!(
            resolved["X"], "from-a",
            "carrier A sorts before B ⇒ a.env wins X (first-wins in carrier-key order)"
        );
        assert_eq!(resolved["Y"], "only-a");

        // alphabetical, NOT insertion/declaration order: carriers ZED/AUL — AUL sorts first
        // regardless of which file was "listed first" in any authoring view
        write_with_mode(&dir.join("z.env"), "X=from-zed\n", 0o600);
        write_with_mode(&dir.join("aul.env"), "X=from-aul\n", 0o600);
        let resolved2 = r
            .resolve_env(&env_map(&[("ZED", "env_file:z.env"), ("AUL", "env_file:aul.env")]))
            .unwrap();
        assert_eq!(
            resolved2["X"], "from-aul",
            "merge order is alphabetical by carrier key, not declaration order"
        );
    }

    /// E7 (review): a bare `secret:` / `env_file:` prefix with an empty name/path is refused
    /// DEFENSIVELY at the secrets layer (validate.rs refuses it earlier with `desired.ref_empty`).
    #[test]
    fn empty_secret_and_env_file_refs_refuse_defensively_at_secrets_layer() {
        let tmp = TempDir::new("sec-empty-refs");
        let dir = tmp.path().join("secrets");
        fs::create_dir_all(&dir).unwrap();
        let mut r = SecretResolver::open(&dir, None).unwrap();
        let e = r.resolve_env(&env_map(&[("S", "secret:")])).unwrap_err();
        assert_eq!(e.code(), "secret_escape", "empty secret name refused defensively: {e}");
        let e = r.resolve_env(&env_map(&[("E", "env_file:")])).unwrap_err();
        assert_eq!(e.code(), "env_file_escape", "empty env_file path refused defensively: {e}");
        // and the waiting channel classifies them as errors, never as missing/waiting
        assert!(
            r.missing_refs(&env_map(&[("S", "secret:"), ("E", "env_file:")])).is_empty(),
            "empty refs are error class, never waiting_for_secret"
        );
    }

    // ---------- round-2 review hardening (tests-review CRITICAL-2 + warnings) ----------

    #[test]
    fn capped_read_reports_the_exact_max_plus_one_ingest_count() {
        // CRITICAL-2: pin the CAP itself (65537 bytes ingested), not just "past 65536" —
        // removing .take() must make THIS assertion fail.
        let tmp = TempDir::new("sec-capcount");
        let path = tmp.path().join("grown.env");
        write_with_mode(&path, &"x".repeat(MAX_SECRET_BYTES), 0o600);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"tailover").unwrap();
        }
        let file = open_nofollow(&path, GatedFile::EnvFile).unwrap();
        // gate passes fstat? file is now > cap -> gate rejects first; skip gate, read capped
        let e = read_capped_fd(&file, &path, GatedFile::EnvFile).unwrap_err();
        let msg = e.message.clone();
        assert!(
            msg.contains(&format!("returned {} bytes", MAX_SECRET_BYTES + 1)),
            "must pin ingest == MAX+1 exactly: {msg}"
        );
    }

    #[test]
    fn missing_refs_dedup_repeated_references() {
        // W: two carriers referencing the SAME absent ref must collapse to one entry.
        let tmp = TempDir::new("sec-dedup");
        let dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&dir).unwrap();
        let mut r = SecretResolver::open(&dir, None).unwrap();
        let m = env_map(&[
            ("A", "secret:absent_key"),
            ("B", "secret:absent_key"),
            ("C", "env_file:absent.env"),
            ("D", "env_file:absent.env"),
        ]);
        let got = r.missing_refs(&m);
        assert_eq!(
            got,
            vec!["env_file:absent.env".to_string(), "secret:absent_key".to_string()],
            "dedup+sort pinned: {got:?}"
        );
        // the error path carries the same deduped shape
        let e = r.resolve_env(&m).unwrap_err();
        assert_eq!(e.missing.len(), 2, "error refs deduped: {:?}", e.missing);
        assert_eq!(e.message, "env_file:absent.env,secret:absent_key");
    }

    #[test]
    fn env_file_bom_semantics_pinned_at_parser_layer() {
        // W: only ONE leading BOM is stripped; BOMs elsewhere are data. A global
        // replace('\u{feff}',"") mutation would silently merge/clean corrupt payloads.
        let got = parse_env_file("\u{feff}\u{feff}K=first\nA=1\nB=\u{feff}x\n").unwrap();
        // first line after stripping ONE leading BOM still carries one -> key is "\u{feff}K"
        assert_eq!(got.get("\u{feff}K").map(String::as_str), Some("first"), "{got:?}");
        assert_eq!(got.get("A").map(String::as_str), Some("1"), "{got:?}");
        // mid-line BOM stays in the VALUE verbatim
        assert_eq!(got.get("B").map(String::as_str), Some("\u{feff}x"), "{got:?}");
    }

    #[test]
    fn fifo_secret_reference_fails_fast_never_hangs() {
        // MAJOR-4 regression: open() on a FIFO used to block before the regular-file gate.
        // O_NONBLOCK must make the whole flow return an error immediately.
        let tmp = TempDir::new("sec-fifo");
        let dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("f.fifo");
        let st = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo available");
        assert!(st.success());
        // the resolver's fail-closed scan must reject the FIFO at OPEN, fast and as an
        // ERROR class (never missing/waiting) — and O_NONBLOCK guarantees no hang even if
        // a later flow opens the path directly.
        let start = std::time::Instant::now();
        let e = secret_err(SecretResolver::open(&dir, None).unwrap_err());
        let elapsed = start.elapsed();
        assert!(
            e.code.contains("not_regular") || e.code.contains("secret"),
            "FIFO must be an error class, got {}: {}",
            e.code,
            e.message
        );
        assert!(elapsed.as_secs() < 5, "FIFO scan/open must fail fast, took {elapsed:?}");
        // direct open_nofollow on the FIFO (the MAJOR-4 path) must not block either
        let f = open_nofollow(&fifo, GatedFile::Secret);
        if let Ok(file) = f {
            let e = gate_opened_fd(&file, &fifo, GatedFile::Secret).unwrap_err();
            assert!(e.code.contains("not_regular"), "gate must reject FIFO: {:?}", e.code);
        }
    }
}
