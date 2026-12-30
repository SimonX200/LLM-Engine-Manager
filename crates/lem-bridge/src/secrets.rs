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
#[path = "internal_tests/secrets.rs"]
mod internal_tests;
