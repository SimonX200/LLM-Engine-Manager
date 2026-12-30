//! §4.4 secrets model (full v1): contained resolution of `secret:<name>` and `env_file:<path>`
//! references, the read-only secret-directory mode gate, `missing_secret` waiting support, and
//! the conservative scrub set for log records.
//!
//! Rules (§4.4):
//! - `bundle.json` never carries a resolved value — only `secret:<name>` or `env_file:<path>`.
//! - `secret:<name>` resolves locally from the read-only secrets dir `<root>/<name>`; each entry
//!   in that dir must be a regular file, group/other permissions clear (`mode & 0o077 == 0`,
//!   0400/0600 accepted), owner-readable and at most 64 KiB — otherwise fail closed with code
//!   `secret_mode` / `secret_not_regular` / `secret_size`.
//! - Containment: path resolution canonicalizes both the root and the target and requires the
//!   canonical target to stay under the root. Any symlink escape, absolute/`..` secret reference
//!   or contained-root escape fails closed (`secret_escape` / `env_file_escape`) rather than
//!   becoming a path-traversal surprise at spawn.
//! - A missing secret or env_file is a refusal, never an empty string: `missing_secret` (the
//!   supervisor maps it to `waiting_for_secret`, §4.4 boot policy).
//! - `env_file:<path>` parses `KEY=VALUE` lines (blank lines and `#` comments skipped; first
//!   occurrence of a KEY wins; values verbatim, trimmed only of trailing `\r\n`, so trailing
//!   spaces survive). Parsed keys merge into the resolved env map. Precedence, documented:
//!   an explicit env entry — `secret:` or plain literal — wins over an `env_file` value for the
//!   same key; env_file keys are merged only where the env map does not already define that
//!   key. The env_file directive's carrier key itself is consumed (not passed literally).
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
/// Group/other permission bits must all be clear (mode & 0o077 == 0).
pub const SECRET_MODE_FORBIDDEN_MASK: u32 = 0o077;
/// Owner must at least be able to read the secret file (0400/0600 ok).
pub const SECRET_OWNER_READ_BIT: u32 = 0o400;

/// Typed fail-closed error with a stable code. `missing_secret` carries the missing refs list
/// (`missing`) so `waiting_for_secret` status and the error message stay one source.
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
    SecretError::missing_refs(vec![name.to_string()])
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
    if mode & SECRET_MODE_FORBIDDEN_MASK != 0 || mode & SECRET_OWNER_READ_BIT == 0 {
        return Err(SecretError::new(
            "secret_mode",
            format!(
                "secret file {} mode {:04o}: group/other bits must be clear and owner-readable \
                 (mode & 0o077 == 0; 0400/0600 ok)",
                path.display(),
                mode
            ),
        ));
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

/// Validate every entry in the secrets root: canonical containment (rejecting any symlink/`..`
/// escape), regular file, mode & 0o077 == 0, owner-readable, size <= 64 KiB.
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

/// Parse an `env_file` body: skip blank lines and `#` comments; split on the first `=`;
/// first occurrence of a key wins; values are kept verbatim, trimming ONLY trailing `\r\n`
/// characters (trailing spaces survive); keys are trimmed. Lines without `=` are skipped.
fn parse_env_file(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let trimmed_start = line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let Some((key_raw, value)) = line.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        if key.is_empty() {
            continue;
        }
        if !out.contains_key(key) {
            out.insert(key.to_string(), value.to_string());
        }
    }
    out
}

/// Trim trailing newline characters only (CR/LF); never trims other whitespace (§4.4).
fn trim_trailing_newline(s: &str) -> String {
    s.trim_end_matches(|c| c == '\r' || c == '\n').to_string()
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
    /// - `env_file:<path>` → parse KEY=VALUE lines, keys merge into env; the directive carrier
    ///   key is consumed; explicit `secret:` / plain env entries win over env_file values for
    ///   the same key; missing / escaping path ⇒ refusal;
    /// - plain values pass through untouched.
    ///
    /// Every resolved `secret:` and `env_file:` value is recorded for the conservative scrub
    /// set; plain literal values never are. On missing refs (secret or env_file) the returned
    /// error has code `missing_secret` and `missing` lists legacy bare secret names plus
    /// `env_file:<path>` entries (sorted, deduped).
    pub fn resolve_env(
        &mut self,
        env: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, SecretError> {
        let mut missing: Vec<String> = Vec::new();
        let mut from_files: BTreeMap<String, String> = BTreeMap::new();

        // Pass 1: env_file directives (BTreeMap key order deterministic; first file wins a key)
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
    /// against this resolver's roots. Lists both kinds — `secret:<name>` refs with no resolvable
    /// file (+ escaping symlink/`..`) and `env_file:<path>` paths missing/escaping — prefixed,
    /// sorted and deduped. T4's supervisor maps a non-empty result to WaitingForSecret.
    pub fn missing_secret_refs(&self, b: &Bundle) -> Vec<String> {
        self.missing_refs(&desired_env_refs(b))
    }

    /// Pre-check which refs in a bundle env map are unresolvable against this resolver's roots
    /// (missing file / escaping path); result entries are prefixed `secret:<name>` /
    /// `env_file:<path>`, sorted and deduped. Does NOT fail on mode/size — those are fail-closed
    /// resolution errors, not waiting_for_secret refs.
    pub fn missing_refs(&self, env: &BTreeMap<String, String>) -> Vec<String> {
        let mut out = Vec::new();
        for value in env.values() {
            if let Some(name) = value.strip_prefix("secret:") {
                if !self.secret_resolvable(name) {
                    out.push(format!("secret:{name}"));
                }
            } else if let Some(path) = value.strip_prefix("env_file:") {
                if !self.env_file_resolvable(path) {
                    out.push(format!("env_file:{path}"));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn secret_resolvable(&self, name: &str) -> bool {
        let Some(root) = &self.root else {
            return false;
        };
        if check_secret_ref_lexical(name).is_err() {
            return false;
        }
        let candidate = root.join(name);
        let Ok(sym) = fs::symlink_metadata(&candidate) else {
            return false;
        };
        if sym.is_dir() {
            return false;
        }
        match fs::canonicalize(&candidate) {
            Ok(canon) => canon != *root
                && canon.starts_with(root)
                && fs::metadata(&canon).map(|m| m.is_file()).unwrap_or(false),
            Err(_) => false,
        }
    }

    fn env_file_resolvable(&self, ref_path: &str) -> bool {
        matches!(self.locate_env_file(ref_path), Ok(Some(_)))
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
        // resolve-time containment (catches symlinks created after open) + mode/size gate
        let canon = canonical_under(&candidate, &root, "secret_escape", "secret reference")?;
        let meta = fs::metadata(&canon).map_err(|e| {
            SecretError::new("secret_read", format!("metadata {}: {e}", canon.display()))
        })?;
        check_secret_file_meta(&canon, &meta)?;
        let bytes = fs::read(&canon).map_err(|e| {
            SecretError::new("secret_read", format!("read {}: {e}", canon.display()))
        })?;
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(SecretError::new(
                "secret_size",
                format!("secret {} exceeds {MAX_SECRET_BYTES} bytes", canon.display()),
            ));
        }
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
    /// Ok(None) = not found (missing ref, refusal at resolve); Err = escape/size/type violation.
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
        let meta = fs::metadata(&canon).map_err(|e| {
            SecretError::new("env_file_read", format!("metadata {}: {e}", canon.display()))
        })?;
        if !meta.file_type().is_file() {
            return Err(SecretError::new(
                "env_file_not_regular",
                format!("env_file {} is not a regular file", canon.display()),
            ));
        }
        if meta.len() > MAX_SECRET_BYTES as u64 {
            return Err(SecretError::new(
                "env_file_size",
                format!(
                    "env_file {} is {} bytes, cap is {} bytes",
                    canon.display(),
                    meta.len(),
                    MAX_SECRET_BYTES
                ),
            ));
        }
        Ok(Some(canon))
    }

    fn load_env_file(&mut self, ref_path: &str) -> Result<BTreeMap<String, String>, SecretError> {
        let Some(canon) = self.locate_env_file(ref_path)? else {
            return Err(missing_env_file_ref(ref_path));
        };
        let bytes = fs::read(&canon).map_err(|e| {
            SecretError::new("env_file_read", format!("read {}: {e}", canon.display()))
        })?;
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(SecretError::new(
                "env_file_size",
                format!("env_file {} exceeds {MAX_SECRET_BYTES} bytes", canon.display()),
            ));
        }
        let text = String::from_utf8(bytes).map_err(|e| {
            SecretError::new("env_file_utf8", format!("env_file {} is not UTF-8: {e}", canon.display()))
        })?;
        let parsed = parse_env_file(&text);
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
        assert_eq!(
            vals,
            collect_secret_values(&vals),
            "secret_values must be normalized dedup sorted longest-first"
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
        assert_eq!(e.missing, vec!["absent_key".to_string(), "env_file:absent.env".to_string()]);
        assert_eq!(e.to_string(), "missing_secret: absent_key,env_file:absent.env");

        // free wrapper has the same refusal and no partial env result
        let e = resolve_env(&env_map(&[("API_KEY", "secret:absent_key")]), Some(&dir)).unwrap_err();
        assert_eq!(e.code(), "missing_secret");
        assert_eq!(e.missing, vec!["absent_key".to_string()]);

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
        assert_eq!(
            got,
            vec![
                "env_file:absent.env".to_string(),
                "secret:../outside".to_string(),
                "secret:absent_key".to_string(),
            ],
            "both kinds listed, prefixed, sorted; resolvable refs and plain literals absent"
        );
        // no root configured: every ref is unresolvable, still both kinds
        let all = missing_secret_refs(&b, None);
        assert_eq!(
            all,
            vec![
                "env_file:absent.env".to_string(),
                "env_file:present.env".to_string(),
                "secret:../outside".to_string(),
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
}
