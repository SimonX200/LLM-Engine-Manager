//! lem-store — git + artifact access (§4.1, §5). Spike-grade: shells out to the `git` binary
//! (§18; the product uses gix/libgit later — the *contract* here is what matters: every mutation
//! is one commit, revisions are content-addressed, artifacts are sha256-named, git never holds
//! raw log bytes (§5.3)).
use lem_proto::{now_utc, sha256_hex};
use std::path::{Path, PathBuf};
use std::process::Command;

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

/// Typed invalid-metadata failure: commit metadata (`msg`, `actor`, `reason`, definition name)
/// is rejected when it carries newline/CR/NUL — a usage error, never silently collapsed.
#[derive(Debug)]
pub struct UsageError(pub String);
impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UsageError {}

/// Canonical definition revision (P2/T1 decision record, PLAN §5.1/§5.2/§5.3): first 16 hex
/// chars of sha256 over the definition UNIT bytes — `definition.toml` file bytes followed by
/// `extract.toml` file bytes, in that order. One unit identity: re-rendering a run needs both
/// the schema/launch and the extraction rules, so both files hash as one revision.
/// `[id].version` (u32) stays display metadata only and is never used as a revision.
pub fn definition_unit_rev_bytes(definition_toml: &[u8], extract_toml: &[u8]) -> String {
    let mut unit = Vec::with_capacity(definition_toml.len() + extract_toml.len());
    unit.extend_from_slice(definition_toml);
    unit.extend_from_slice(extract_toml);
    sha256_hex(&unit)[..16].to_string()
}

pub struct Store {
    pub path: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> R<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Raw stdout bytes from git (never lossy/trimmed): content hashes must see exactly the blob bytes.
fn git_bytes(dir: &Path, args: &[&str]) -> R<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(out.stdout)
}

/// Reject commit-message injection: metadata fields are single-line records, never a channel
/// for extra trailers (`Lem-Revision`, `Lem-Actor`, ...). Contract: reject with a usage error
/// rather than silently collapsing newlines.
fn reject_ctrl(field: &str, value: &str) -> Result<(), UsageError> {
    if value.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0) {
        return Err(UsageError(format!(
            "usage error: commit {field} must not contain newline, CR or NUL"
        )));
    }
    Ok(())
}

/// Pre-write validation for commit metadata (`msg`, `actor`, `reason`) — the SAME rules as the
/// defense-in-depth check inside `Store::commit_files`. CLI mutation paths call this BEFORE any
/// `write_uncommitted` so a rejected metadata field is atomic: the store stays byte-identical to
/// its pre-rejection state (no mutated `desired.toml`, no dirty git index).
pub fn validate_commit_meta(msg: &str, actor: &str, reason: &str) -> Result<(), UsageError> {
    reject_ctrl("message", msg)?;
    reject_ctrl("actor", actor)?;
    reject_ctrl("reason", reason)?;
    Ok(())
}

/// Pre-write validation for a definition name (TOML `[id].name` or CLI `--name`): same
/// single-line/injection rule as `commit_files`' `Lem-Definition` validation. Must run before
/// writing `definitions/<name>/…` files.
pub fn validate_definition_name(name: &str) -> Result<(), UsageError> {
    reject_ctrl("definition name", name)?;
    Ok(())
}

impl Store {
    pub fn init(path: &Path) -> R<Store> {
        std::fs::create_dir_all(path)?;
        git(path, &["init", "-b", "main"])?;
        // hermetic: never depend on the machine's global identity
        git(path, &["config", "user.email", "lem@localhost"])?;
        git(path, &["config", "user.name", "lem"])?;
        git(path, &["config", "commit.gpgsign", "false"])?;
        Ok(Store { path: path.to_path_buf() })
    }

    pub fn open(path: &Path) -> R<Store> {
        if !path.join(".git").exists() {
            return Err(format!("not a git store: {}", path.display()).into());
        }
        Ok(Store { path: path.to_path_buf() })
    }

    /// one mutation = one commit (§5.1). Returns the commit sha (16 hex) and appends no history
    /// rewriting anywhere. `--allow-empty` so an intentional re-commit is still a record.
    ///
    /// Message composition is central here (§5.1): the subject as passed, then the structured
    /// metadata — actor and reason — and the content-addressed trailers `Lem-Revision: <16 hex>`
    /// (one per committed file) plus `Lem-Definition: <name>@<rev>` for definition commits.
    ///
    /// The trailer values hash the **staged blob** (`git cat-file blob :<rel>` after `git add`),
    /// never the working tree: the bytes the commit records and the bytes the trailer names are
    /// the same staged bytes (no TOCTOU). Metadata fields (`msg`, `actor`, `reason`, definition
    /// name) are validated before composition so no field can inject an extra trailer line.
    pub fn commit_files(&self, rels: &[&str], msg: &str, actor: &str, reason: &str) -> R<String> {
        // Defense-in-depth: CLI paths also call validate_commit_meta/validate_definition_name
        // before writing anything, so rejection happens atomically on disk too.
        validate_commit_meta(msg, actor, reason)?;
        let def_name = definition_name(rels);
        if let Some(name) = &def_name {
            validate_definition_name(name)?;
        }
        let result = (|| -> R<String> {
            for rel in rels {
                git(&self.path, &["add", "--", rel])?;
            }
            let mut full = format!(
                "{msg}\n\nactor: {actor}\nreason: {reason}\nLem-Actor: {actor}\nLem-Date: {}",
                now_utc()
            );
            for rel in rels {
                // a staged deletion has no index blob: skip its Lem-Revision trailer.
                if let Some(rev) = self.staged_revision_if_blob(rel)? {
                    full.push_str(&format!("\nLem-Revision: {rev}"));
                }
            }
            if let Some(name) = &def_name {
                let drel = format!("definitions/{name}/definition.toml");
                if staged_blob_exists(&self.path, &drel)? {
                    // P2/T1: the trailer carries the canonical UNIT revision (definition.toml
                    // ++ extract.toml staged bytes), the same hash bundles and run records use.
                    full.push_str(&format!(
                        "\nLem-Definition: {name}@{}",
                        self.staged_definition_unit_rev(name)?
                    ));
                }
            }
            git(&self.path, &["commit", "--allow-empty", "-m", &full])?;
            let sha = git(&self.path, &["rev-parse", "--short=16", "HEAD"])?;
            Ok(sha)
        })();
        match result {
            Ok(sha) => Ok(sha),
            Err(e) => {
                // Any git failure after staging starts must not leave a dirty index. Best-effort
                // `git reset` unstages all; if reset itself fails the original error is returned.
                let _ = git(&self.path, &["reset"]);
                Err(e)
            }
        }
    }

    /// Revision id of the staged blob, or `None` when the index holds no blob for `rel` (a
    /// staged deletion/rename source, §5.1): such paths carry no `Lem-Revision` trailer. Note
    /// `Lem-Definition` uses the canonical UNIT revision of definition.toml + extract.toml
    /// (`staged_definition_unit_rev`), not this single-file revision.
    /// Fail-closed on git errors (corrupt index/repo ⇒ Err, never silently None).
    fn staged_revision_if_blob(&self, rel: &str) -> R<Option<String>> {
        if !staged_blob_exists(&self.path, rel)? {
            return Ok(None);
        }
        Ok(Some(self.staged_revision_of(rel)?))
    }

    /// revision id of the staged blob, i.e. the exact bytes this commit will contain (§5:
    /// `Lem-Revision: <16 hex>`). Call after `git add`; used by `commit_files` and by
    /// post-commit callers (the index still holds the same blob after commit).
    pub fn staged_revision_of(&self, rel: &str) -> R<String> {
        let bytes = git_bytes(&self.path, &["cat-file", "blob", &format!(":{rel}")])?;
        Ok(sha256_hex(&bytes)[..16].to_string())
    }

    /// Unit revision over the staged blobs of definition.toml + extract.toml (§5.1 trailer
    /// integrity: staged bytes, never the mutable working tree). An absent staged extract
    /// blob contributes empty bytes so definition-only commits stay deterministic.
    fn staged_definition_unit_rev(&self, name: &str) -> R<String> {
        let drel = format!("definitions/{name}/definition.toml");
        let erel = format!("definitions/{name}/extract.toml");
        let def = git_bytes(&self.path, &["cat-file", "blob", &format!(":{drel}")])?;
        let ext = if staged_blob_exists(&self.path, &erel)? {
            git_bytes(&self.path, &["cat-file", "blob", &format!(":{erel}")])?
        } else {
            Vec::new()
        };
        Ok(definition_unit_rev_bytes(&def, &ext))
    }

    /// Canonical definition unit revision from the working tree (P2/T1 decision record):
    /// sha256(`definitions/<name>/definition.toml` bytes ++ `definitions/<name>/extract.toml`
    /// bytes)[:16] — definition.toml bytes first, extract.toml bytes second. Read paths
    /// (bundle build, status) use this so the revision names the bytes they just read; commit
    /// trailers use `staged_definition_unit_rev` to name committed bytes instead.
    pub fn definition_unit_rev(&self, name: &str) -> R<String> {
        let def = self.read(&format!("definitions/{name}/definition.toml"))?;
        let ext = self.read(&format!("definitions/{name}/extract.toml"))?;
        Ok(definition_unit_rev_bytes(&def, &ext))
    }

    /// revision id of a file's content (§5: `Lem-Revision: <16 hex>`) — content-addressed so it
    /// is stable, diffable and cannot lie about which bytes it names. NOTE: this reads the
    /// **working tree**; read paths (config.get, engines.list, bundle rendering) use it so the
    /// id names the bytes they just read, while commit trailers / post-commit results use
    /// `staged_revision_of` to name the committed blob instead of a mutable worktree copy.
    pub fn revision_of(&self, rel: &str) -> R<String> {
        Ok(sha256_hex(&self.read(rel)?)[..16].to_string())
    }

    pub fn read(&self, rel: &str) -> R<Vec<u8>> {
        Ok(std::fs::read(self.path.join(rel))?)
    }

    pub fn read_str(&self, rel: &str) -> R<String> {
        Ok(String::from_utf8(self.read(rel)?)?)
    }

    pub fn exists(&self, rel: &str) -> bool {
        self.path.join(rel).exists()
    }

    pub fn write_uncommitted(&self, rel: &str, bytes: &[u8]) -> R<()> {
        let p = self.path.join(rel);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(p, bytes)?;
        Ok(())
    }

    pub fn bridges(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.path.join("bridges")) {
            for e in rd.flatten() {
                if e.path().join("desired.toml").exists() {
                    if let Some(n) = e.file_name().to_str() {
                        v.push(n.to_string());
                    }
                }
            }
        }
        v.sort();
        v
    }

    pub fn definitions(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.path.join("definitions")) {
            for e in rd.flatten() {
                if e.path().join("definition.toml").exists() {
                    if let Some(n) = e.file_name().to_str() {
                        v.push(n.to_string());
                    }
                }
            }
        }
        v.sort();
        v
    }

    /// append one line to bridges/<name>/history/index.jsonl (§5.1) — the caller commits.
    pub fn append_index(&self, bridge: &str, line: &serde_json::Value) -> R<()> {
        use std::io::Write;
        let p = self
            .path
            .join(format!("bridges/{bridge}/history/index.jsonl"));
        std::fs::create_dir_all(p.parent().unwrap())?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
        writeln!(f, "{}", serde_json::to_string(line)?)?;
        Ok(())
    }

    pub fn read_index(&self, bridge: &str) -> R<Vec<serde_json::Value>> {
        let p = self
            .path
            .join(format!("bridges/{bridge}/history/index.jsonl"));
        if !p.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for line in String::from_utf8(std::fs::read(p)?)?.lines() {
            if !line.trim().is_empty() {
                out.push(serde_json::from_str(line)?);
            }
        }
        Ok(out)
    }

    pub fn log(&self, n: usize) -> R<String> {
        Ok(git(
            &self.path,
            &["log", &format!("-{n}"), "--pretty=%h %ad %s", "--date=short"],
        )?)
    }
}

/// `definitions/<name>/…` ⇒ the definition a commit belongs to (§5.1 `Lem-Definition` tag).
fn definition_name(rels: &[&str]) -> Option<String> {
    rels.iter().find_map(|rel| {
        let mut p = rel.split('/');
        match (p.next(), p.next(), p.next()) {
            (Some("definitions"), Some(name), Some(_)) => Some(name.to_string()),
            _ => None,
        }
    })
}

/// Whether `rel` exists in the index as a staged blob (`git ls-files --stage -- <rel>`).
/// Fail-closed: a git failure (corrupt index/repo, spawn error) returns Err instead of being
/// mapped to `false`, so a corrupt repo cannot silently drop the `Lem-Definition` trailer.
/// A staged deletion/rename source has no index entry: that is a normal `Ok(false)`.
fn staged_blob_exists(dir: &Path, rel: &str) -> R<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "--stage", "--", rel])
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files --stage -- {rel} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Content-addressed artifact store (§5.3, §15): file name IS the hash; an existing artifact is
/// never rewritten — immutability by construction. (M0 keeps them uncompressed .jsonl; gzip
/// arrives with P2 without touching the contract.)
pub fn put_artifact(root: &Path, bytes: &[u8]) -> R<String> {
    let sha = sha256_hex(bytes);
    let p = artifact_path(root, &sha);
    if p.exists() {
        return Ok(sha); // immutable: identical content, nothing to do
    }
    std::fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &p)?; // atomic publish
    Ok(sha)
}

pub fn artifact_path(root: &Path, sha: &str) -> PathBuf {
    root.join(&sha[..2]).join(format!("{sha}.jsonl"))
}

#[cfg(test)]
#[path = "internal_tests/store.rs"]
mod internal_tests;
