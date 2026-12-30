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
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

    /// RAII temp-dir guard: cleaned even when a test panics mid-way (§ tests must not leak).
    struct TempDir {
        path: PathBuf,
    }
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "lem-store-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Exact §5.1 `Lem-Date` shape: UTC RFC 3339 with milliseconds and field ranges.
    fn is_lem_date_rfc3339_ms(ts: &str) -> bool {
        if ts.len() != 24 {
            return false;
        }
        let b = ts.as_bytes();
        if b[4] != b'-'
            || b[7] != b'-'
            || b[10] != b'T'
            || b[13] != b':'
            || b[16] != b':'
            || b[19] != b'.'
            || b[23] != b'Z'
        {
            return false;
        }
        let digit = |range: std::ops::Range<usize>| ts[range].bytes().all(|c| c.is_ascii_digit());
        if ![0..4, 5..7, 8..10, 11..13, 14..16, 17..19, 20..23]
            .iter()
            .all(|r| digit(r.clone()))
        {
            return false;
        }
        let y: i64 = ts[0..4].parse().unwrap_or(0);
        let m: i64 = ts[5..7].parse().unwrap_or(0);
        let d: i64 = ts[8..10].parse().unwrap_or(0);
        let hh: i64 = ts[11..13].parse().unwrap_or(0);
        let mm: i64 = ts[14..16].parse().unwrap_or(0);
        let ss: i64 = ts[17..19].parse().unwrap_or(0);
        let ms: i64 = ts[20..23].parse().unwrap_or(0);
        y >= 2025 && y <= 2100
            && (1..=12).contains(&m)
            && (1..=31).contains(&d)
            && (0..=23).contains(&hh)
            && (0..=59).contains(&mm)
            && (0..=59).contains(&ss)
            && (0..=999).contains(&ms)
    }

    #[test]
    fn commit_per_mutation_and_revision_stability() {
        let tmp = TempDir::new("commit");
        let s = Store::init(tmp.path()).unwrap();
        s.write_uncommitted("bridges/b1/desired.toml", b"a = 1\n").unwrap();
        let c1 = s
            .commit_files(&["bridges/b1/desired.toml"], "set a", "pi-main", "test")
            .unwrap();
        let r1 = s.revision_of("bridges/b1/desired.toml").unwrap();
        s.write_uncommitted("bridges/b1/desired.toml", b"a = 2\n").unwrap();
        let c2 = s
            .commit_files(&["bridges/b1/desired.toml"], "set a again", "pi-main", "test")
            .unwrap();
        let r2 = s.revision_of("bridges/b1/desired.toml").unwrap();
        assert_ne!(c1, c2, "two mutations = two commits");
        assert_ne!(r1, r2, "content changed ⇒ new revision");
        assert_eq!(r2, sha256_hex(b"a = 2\n")[..16].to_string());
        assert_eq!(s.bridges(), vec!["b1".to_string()]);
    }

    #[test]
    fn content_addressing_third_commit_exists_and_reuses_revision_of_first() {
        let tmp = TempDir::new("content");
        let s = Store::init(tmp.path()).unwrap();
        let rel = "bridges/b1/desired.toml";

        s.write_uncommitted(rel, b"a = 1\n").unwrap();
        let c1 = s.commit_files(&[rel], "set a to 1", "tester", "first value").unwrap();
        let r1 = s.revision_of(rel).unwrap();
        assert_eq!(r1, sha256_hex(b"a = 1\n")[..16].to_string());

        s.write_uncommitted(rel, b"a = 2\n").unwrap();
        let c2 = s.commit_files(&[rel], "set a to 2", "tester", "second value").unwrap();
        let r2 = s.revision_of(rel).unwrap();
        assert_ne!(c1, c2);
        assert_ne!(r1, r2, "content changed ⇒ new revision");

        // content returns to the first value: a NEW commit (the mutation is recorded — never
        // deduped) but the content-addressed revision equals the first revision.
        s.write_uncommitted(rel, b"a = 1\n").unwrap();
        let c3 = s.commit_files(&[rel], "set a back to 1", "tester", "rollback to first value").unwrap();
        let r3 = s.revision_of(rel).unwrap();
        assert_ne!(c3, c1, "third mutation must be its own commit (not deduped)");
        assert_ne!(c3, c2);
        assert_eq!(r3, r1, "same content ⇒ same content-addressed revision");
        assert_eq!(r3, sha256_hex(b"a = 1\n")[..16].to_string());

        assert_eq!(s.log(10).unwrap().lines().count(), 3, "three mutations = three commits");

        // §5.1 trailers: actor, reason, Lem-Actor, Lem-Date, Lem-Revision (0b95990)
        let body = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body.contains("set a back to 1"), "{body}");
        assert!(body.contains("actor: tester"), "{body}");
        assert!(body.contains("reason: rollback to first value"), "{body}");
        assert!(body.contains("Lem-Actor: tester"), "{body}");
        let lem_date = body
            .lines()
            .find_map(|l| l.strip_prefix("Lem-Date: "))
            .unwrap_or_else(|| panic!("missing Lem-Date trailer: {body}"));
        assert!(
            is_lem_date_rfc3339_ms(lem_date),
            "Lem-Date trailer is not RFC3339-ms YYYY-MM-DDTHH:MM:SS.mmmZ: {lem_date:?}\n{body}"
        );
        assert!(body.contains(&format!("Lem-Revision: {r3}")), "{body}");
        // first commit trailer carries the first revision
        let first_args = vec!["log", "-1", "--format=%B", c1.as_str()];
        let first_body = git(&s.path, &first_args).unwrap();
        assert!(first_body.contains(&format!("Lem-Revision: {r1}")), "{first_body}");
        assert!(first_body.contains("actor: tester") && first_body.contains("reason: first value"));
    }

    #[test]
    fn definition_commit_carries_lem_definition_trailer_with_matching_rev() {
        let tmp = TempDir::new("defcommit");
        let s = Store::init(tmp.path()).unwrap();
        let def = "definitions/demo/definition.toml";
        let ext = "definitions/demo/extract.toml";
        let def_bytes = b"[id]\nname = \"demo\"\nversion = 1\n";
        let ext_bytes = b"[level.default]\nregex = 'x'\n";
        s.write_uncommitted(def, def_bytes).unwrap();
        s.write_uncommitted(ext, ext_bytes).unwrap();
        s.commit_files(
            &[def, ext],
            "definition: demo updated",
            "tester",
            "seed definition",
        )
        .unwrap();
        let body = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        let def_rev = s.revision_of(def).unwrap();
        let ext_rev = s.revision_of(ext).unwrap();
        // P2/T1 canonical unit rev: sha256(definition.toml ++ extract.toml)[:16]
        let mut unit_bytes = def_bytes.to_vec();
        unit_bytes.extend_from_slice(ext_bytes);
        let unit_rev = sha256_hex(&unit_bytes)[..16].to_string();
        assert_eq!(unit_rev.len(), 16);
        assert_eq!(s.definition_unit_rev("demo").unwrap(), unit_rev);
        assert_eq!(definition_unit_rev_bytes(def_bytes, ext_bytes), unit_rev);
        assert!(body.contains(&format!("Lem-Revision: {def_rev}")), "{body}");
        assert!(body.contains(&format!("Lem-Revision: {ext_rev}")), "{body}");
        assert!(body.contains(&format!("Lem-Definition: demo@{unit_rev}")), "{body}");
        assert_ne!(unit_rev, def_rev, "unit rev covers both files, not definition.toml alone");
        assert!(
            !body.contains(&format!("Lem-Definition: demo@{def_rev}")),
            "Lem-Definition trailer must name the unit revision, not definition.toml-only bytes: {body}"
        );
        assert!(body.contains("actor: tester") && body.contains("reason: seed definition"));
    }

    #[test]
    fn definition_unit_rev_orders_def_then_ext_bytes_and_tracks_each_file() {
        let tmp = TempDir::new("unitrev");
        let s = Store::init(tmp.path()).unwrap();
        let def = "definitions/demo/definition.toml";
        let ext = "definitions/demo/extract.toml";
        let def_bytes = b"[id]\nname = \"demo\"\nversion = 1\n";
        let ext_bytes = b"[level.default]\nregex = 'x'\n";
        s.write_uncommitted(def, def_bytes).unwrap();
        s.write_uncommitted(ext, ext_bytes).unwrap();
        let c1 = s
            .commit_files(&[def, ext], "definition: demo updated", "tester", "seed")
            .unwrap();
        let unit1 = s.definition_unit_rev("demo").unwrap();
        let mut expected1 = def_bytes.to_vec();
        expected1.extend_from_slice(ext_bytes);
        assert_eq!(unit1, sha256_hex(&expected1)[..16].to_string());
        assert_eq!(unit1.len(), 16);
        assert!(unit1.chars().all(|c| c.is_ascii_hexdigit()));
        // Order is part of the contract: definition.toml bytes first, then extract.toml bytes.
        assert_ne!(
            definition_unit_rev_bytes(ext_bytes, def_bytes),
            unit1,
            "unit bytes must be definition.toml followed by extract.toml"
        );

        // extract-only edit changes the unit revision; definition.toml bytes are untouched.
        let def_rev_before = s.revision_of(def).unwrap();
        let ext2 = b"[level.default]\nregex = 'y'\n";
        s.write_uncommitted(ext, ext2).unwrap();
        let c2 = s
            .commit_files(&[ext], "extract: append rule to demo", "tester", "rule edit")
            .unwrap();
        let unit2 = s.definition_unit_rev("demo").unwrap();
        let mut expected2 = def_bytes.to_vec();
        expected2.extend_from_slice(ext2);
        assert_eq!(unit2, sha256_hex(&expected2)[..16].to_string());
        assert_ne!(unit2, unit1, "an extract edit must change the unit revision");
        assert_eq!(s.revision_of(def).unwrap(), def_rev_before, "definition.toml bytes untouched");
        let body = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body.contains(&format!("Lem-Definition: demo@{unit2}")), "{body}");
        assert_ne!(c1, c2);
    }

    #[test]
    fn commit_metadata_injection_is_refused_with_usage_error() {
        let tmp = TempDir::new("inject");
        let s = Store::init(tmp.path()).unwrap();
        let rel = "bridges/b1/desired.toml";
        s.write_uncommitted(rel, b"a = 1\n").unwrap();
        let base = s.commit_files(&[rel], "set a", "tester", "baseline").unwrap();

        s.write_uncommitted(rel, b"a = 2\n").unwrap();
        let attacks = [
            ("ok", "tester", "fine\nLem-Revision: deadbeefdeadbeef"),
            ("ok\nLem-Revision: deadbeefdeadbeef", "tester", "fine"),
            ("ok", "tester\nLem-Actor: attacker", "fine"),
            ("ok", "tester", "embedded\rCR"),
            ("ok", "tester", "embedded\0NUL"),
        ];
        for (msg, actor, reason) in attacks {
            let err = s
                .commit_files(&[rel], msg, actor, reason)
                .unwrap_err()
                .to_string();
            assert!(err.contains("usage error"), "{err}");
            assert!(err.contains("newline") || err.contains("CR") || err.contains("NUL"), "{err}");
        }
        let head = git(&s.path, &["rev-parse", "--short=16", "HEAD"]).unwrap();
        assert_eq!(head, base, "a rejected metadata commit must not create a commit");
        let cached = git(&s.path, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(cached.is_empty(), "rejection happens before staging: {cached}");

        // definition name from `definitions/<name>/...` is validated too
        let bad_def = "definitions/bad\nname/definition.toml";
        let err = s
            .commit_files(&[bad_def], "definition: bad", "tester", "fine")
            .unwrap_err()
            .to_string();
        assert!(err.contains("definition name"), "{err}");
        assert_eq!(
            git(&s.path, &["rev-parse", "--short=16", "HEAD"]).unwrap(),
            base
        );
    }

    #[test]
    fn staged_deletion_skips_revision_trailer_and_leaves_clean_index() {
        let tmp = TempDir::new("delete");
        let s = Store::init(tmp.path()).unwrap();
        let rel = "bridges/b1/desired.toml";
        s.write_uncommitted(rel, b"a = 1\n").unwrap();
        let base = s.commit_files(&[rel], "set a", "tester", "baseline").unwrap();

        std::fs::remove_file(s.path.join(rel)).unwrap();
        let del = s
            .commit_files(&[rel], "delete bridge config", "tester", "removed")
            .unwrap();
        assert_ne!(del, base, "deletion is its own commit");

        let body = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body.contains("delete bridge config"), "{body}");
        assert!(body.contains("actor: tester") && body.contains("reason: removed"), "{body}");
        assert!(
            !body.contains("Lem-Revision:"),
            "a staged deletion has no blob revision trailer: {body}"
        );
        let cached = git(&s.path, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(cached.trim().is_empty(), "dirty index after deletion commit: {cached}");
        let status = git(&s.path, &["status", "--porcelain"]).unwrap();
        assert!(status.trim().is_empty(), "store dirty after deletion commit: {status}");
        let names = git(
            &s.path,
            &["diff-tree", "--root", "--no-commit-id", "--name-status", "-r", "HEAD"],
        )
        .unwrap();
        assert!(
            names.lines().any(|l| l.starts_with('D') && l.ends_with(rel)),
            "commit did not record the deletion: {names}"
        );
    }

    #[test]
    fn commit_files_failure_after_staging_unstages_all() {
        let tmp = TempDir::new("resetfail");
        let s = Store::init(tmp.path()).unwrap();
        let rel = "bridges/b1/desired.toml";
        s.write_uncommitted(rel, b"a = 1\n").unwrap();
        s.commit_files(&[rel], "set a", "tester", "baseline").unwrap();
        let head_before = git(&s.path, &["rev-parse", "--short=16", "HEAD"]).unwrap();

        s.write_uncommitted(rel, b"a = 2\n").unwrap();
        // first `git add` stages rel; second add fails inside commit_files after staging
        let err = s
            .commit_files(
                &[rel, "bridges/missing/nope.toml"],
                "set a",
                "tester",
                "mid failure",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("git add") || err.contains("pathspec"), "{err}");
        assert_eq!(
            git(&s.path, &["rev-parse", "--short=16", "HEAD"]).unwrap(),
            head_before
        );
        let cached = git(&s.path, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(
            cached.trim().is_empty(),
            "failure left a dirty index instead of git reset: {cached}"
        );
        let status = String::from_utf8_lossy(
            &git_bytes(&s.path, &["status", "--porcelain"]).unwrap(),
        )
        .into_owned();
        assert!(
            status
                .lines()
                .all(|l| l.starts_with(" M ") || l.starts_with("?? ")),
            "worktree change must remain unstaged: {status:?}"
        );
        assert!(
            status.lines().any(|l| l.starts_with(" M ") && l.ends_with(rel)),
            "worktree edit preserved unstaged: {status:?}"
        );
    }

    #[test]
    fn staged_blob_exists_is_fail_closed_and_false_only_for_absent_index_entry() {
        let tmp = TempDir::new("blobexists");
        let s = Store::init(tmp.path()).unwrap();
        let def = "definitions/demo/definition.toml";
        s.write_uncommitted(def, b"[id]\nname = \"demo\"\nversion = 1\n").unwrap();
        s.commit_files(&[def], "definition: demo", "tester", "baseline").unwrap();
        assert!(staged_blob_exists(&s.path, def).unwrap());
        assert!(
            !staged_blob_exists(&s.path, "definitions/nope/definition.toml").unwrap(),
            "path absent from index is Ok(false)"
        );

        // staged deletion: tracked file removed and removal staged ⇒ no index entry ⇒ Ok(false)
        std::fs::remove_file(s.path.join(def)).unwrap();
        git(&s.path, &["add", "--", def]).unwrap();
        assert!(
            !staged_blob_exists(&s.path, def).unwrap(),
            "staged deletion must be detected as absent index entry"
        );

        // corrupt index: git itself fails ⇒ Err, never mapped to false
        std::fs::write(s.path.join(".git/index"), b"not-a-valid-git-index").unwrap();
        let err = staged_blob_exists(&s.path, def).unwrap_err().to_string();
        assert!(
            err.contains("ls-files") && err.contains("index"),
            "corrupt index must propagate a git error: {err}"
        );
    }

    #[test]
    fn staged_trailers_hash_committed_blob_bytes_not_working_tree() {
        let tmp = TempDir::new("staged");
        let s = Store::init(tmp.path()).unwrap();
        let rel = "bridges/b1/desired.toml";
        s.write_uncommitted(rel, b"a = 1\n").unwrap();
        s.commit_files(&[rel], "set a", "tester", "first value").unwrap();

        // trailer hash equals sha256 of `git show HEAD:<rel>` bytes after commit
        let body = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        let blob = git_bytes(&s.path, &["show", &format!("HEAD:{rel}")]).unwrap();
        assert_eq!(blob, b"a = 1\n");
        let rev = sha256_hex(&blob)[..16].to_string();
        assert!(body.contains(&format!("Lem-Revision: {rev}")), "{body}");

        // staged blob vs mutable working tree: staged_revision_of names the staged bytes,
        // revision_of names the current worktree bytes.
        s.write_uncommitted(rel, b"a = 2\n").unwrap();
        git(&s.path, &["add", "--", rel]).unwrap();
        s.write_uncommitted(rel, b"a = 3\n").unwrap();
        assert_eq!(
            s.staged_revision_of(rel).unwrap(),
            sha256_hex(b"a = 2\n")[..16].to_string()
        );
        assert_eq!(
            s.revision_of(rel).unwrap(),
            sha256_hex(b"a = 3\n")[..16].to_string()
        );
    }

    #[test]
    fn append_and_read_index_roundtrip_preserves_order() {
        let tmp = TempDir::new("index");
        let s = Store::init(tmp.path()).unwrap();
        assert_eq!(s.read_index("nobody").unwrap(), Vec::<serde_json::Value>::new());

        let open = json!({"kind": "open", "run_id": "r1", "seq": 1});
        let close = json!({"kind": "close", "run_id": "r1", "artifact_sha256": "abc"});
        let open2 = json!({"kind": "open", "run_id": "r2", "seq": 2});
        s.append_index("b1", &open).unwrap();
        s.append_index("b1", &close).unwrap();
        s.append_index("b1", &open2).unwrap();

        let got = s.read_index("b1").unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], open);
        assert_eq!(got[1], close);
        assert_eq!(got[2], open2);
        // appended, not rewritten: a second bridge has its own file
        assert_eq!(s.read_index("b2").unwrap(), Vec::<serde_json::Value>::new());
    }

    fn files_with_suffix(dir: &Path, suffix: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let rd = std::fs::read_dir(&d).unwrap_or_else(|err| {
                panic!("files_with_suffix fail-closed: read_dir {d:?} failed: {err}")
            });
            for e in rd {
                let e = e.unwrap_or_else(|err| {
                    panic!("files_with_suffix fail-closed: read_dir entry in {d:?} failed: {err}")
                });
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.to_string_lossy().ends_with(suffix) {
                    out.push(p);
                }
            }
        }
        out
    }

    #[test]
    fn artifact_immutable_and_named_by_hash() {
        let tmp = TempDir::new("artifact");
        let dir = tmp.path().join("artifacts");
        let content = b"hello world\n";
        // Independently precomputed sha256 digests (not a self-comparison against sha256_hex).
        const CONTENT_SHA: &str =
            "a948904f2f0f479b8f8197694b30184b0d2ed1c1cd2a1ec0fb85d299a192a447";
        const OTHER_SHA: &str =
            "94b306c8e7bf7f836da506b6c80297ecfead0481e6fe11086d8433d304a129eb";
        const THIRD_SHA: &str =
            "871165e79bcfc40e364891aa6d990751841aa3cd111ed65f730fd07a15a06287";
        let sha = sha256_hex(content);
        assert_eq!(
            sha, CONTENT_SHA,
            "sha256_hex must match the independently precomputed digest"
        );
        let p = artifact_path(&dir, &sha);

        // current-behavior pin; byte-verification self-heal = P13 hardening candidate
        // put_artifact does not rewrite existing bytes: the content-addressed path exists, so
        // it returns the hash untouched even if the on-disk bytes are garbage.
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let garbage = b"pre-existing-bytes-not-the-hash";
        std::fs::write(&p, garbage).unwrap();
        let got = put_artifact(&dir, content).unwrap();
        assert_eq!(got, sha, "put must return the content hash");
        assert_eq!(
            std::fs::read(&p).unwrap(),
            garbage,
            "existing artifact bytes must survive (immutability by construction)"
        );
        let again = put_artifact(&dir, content).unwrap();
        assert_eq!(again, sha);
        assert_eq!(std::fs::read(&p).unwrap(), garbage, "repeat put must not rewrite");

        // Different content derives a DIFFERENT path; it can never be written under sha's path.
        let other = b"different content\n";
        let sha2 = put_artifact(&dir, other).unwrap();
        assert_eq!(
            sha2, OTHER_SHA,
            "different content must land at its independently precomputed sha"
        );
        assert_ne!(sha2, sha, "different content ⇒ different content-addressed name");
        assert_eq!(std::fs::read(artifact_path(&dir, &sha2)).unwrap(), other);
        assert_eq!(
            std::fs::read(&p).unwrap(),
            garbage,
            "original sha path untouched by a different-content put"
        );

        // Fresh publish is atomic and leaves no .tmp residue; bytes match hash.
        let third = b"fresh publish\n";
        let sha3 = put_artifact(&dir, third).unwrap();
        assert_eq!(
            sha3, THIRD_SHA,
            "fresh publish must match its independently precomputed sha"
        );
        assert_eq!(std::fs::read(artifact_path(&dir, &sha3)).unwrap(), third);
        let tmp_files = files_with_suffix(&dir, ".tmp");
        assert!(tmp_files.is_empty(), "artifact store left .tmp residue: {tmp_files:?}");
    }

    /// Concatenate the definition unit exactly as the contract specifies: definition.toml bytes
    /// first, extract.toml bytes second.
    fn unit_bytes(def: &[u8], ext: &[u8]) -> Vec<u8> {
        let mut v = def.to_vec();
        v.extend_from_slice(ext);
        v
    }

    fn unit_rev_of(def: &[u8], ext: &[u8]) -> String {
        sha256_hex(&unit_bytes(def, ext))[..16].to_string()
    }

    /// W5(c): the unit hash is BYTE-level identity (definition.toml ++ extract.toml raw bytes,
    /// no TOML normalization). Same logical content in a SECOND definition dir — reordered
    /// keys/tables, comment-only and trailing-whitespace changes — must change the hash;
    /// byte-identical content across two dirs gives the identical hash. Documented byte-level
    /// identity: a cosmetic edit to either file changes the unit revision by design.
    #[test]
    fn unit_rev_is_byte_level_two_dirs_reordered_and_whitespace_or_comment_only_differ() {
        let tmp = TempDir::new("bytelevel");
        let s = Store::init(tmp.path()).unwrap();
        let canonical = "[id]\nname = \"demo\"\nversion = 1\n\n[launch]\nexe = \"{{ cfg.exe }}\"\nargs = [\"--serve\"]\n";
        // Same logical TOML: one comment line, tables/key order reordered, trailing whitespace.
        let reordered = "# same logical TOML content: comment-only + reordered tables/keys\n[launch]\nargs = [\"--serve\"]\nexe = \"{{ cfg.exe }}\"\n   \n[id]\nversion = 1\nname = \"demo\"\n";
        let ext = "[level.default]\nregex = 'x'\n";

        // Prove the non-comment, trimmed key/value lines are the same logical set.
        let mut a_lines: Vec<&str> = canonical
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let mut b_lines: Vec<&str> = reordered
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        a_lines.sort_unstable();
        b_lines.sort_unstable();
        assert_eq!(a_lines, b_lines, "same logical key/value lines (reordered/whitespace)");
        assert!(reordered.contains("# same logical") && reordered.contains("   \n"));

        let alpha_def = "definitions/alpha/definition.toml";
        let alpha_ext = "definitions/alpha/extract.toml";
        let beta_def = "definitions/beta/definition.toml";
        let beta_ext = "definitions/beta/extract.toml";
        s.write_uncommitted(alpha_def, canonical.as_bytes()).unwrap();
        s.write_uncommitted(alpha_ext, ext.as_bytes()).unwrap();
        s.write_uncommitted(beta_def, reordered.as_bytes()).unwrap();
        s.write_uncommitted(beta_ext, ext.as_bytes()).unwrap();

        let rev_alpha = s.definition_unit_rev("alpha").unwrap();
        let rev_beta = s.definition_unit_rev("beta").unwrap();
        assert_eq!(rev_alpha, unit_rev_of(canonical.as_bytes(), ext.as_bytes()));
        assert_eq!(rev_beta, unit_rev_of(reordered.as_bytes(), ext.as_bytes()));
        assert_ne!(
            rev_alpha, rev_beta,
            "byte-level identity: reordered keys/comment/trailing whitespace must change the unit hash"
        );

        // Byte-identical content in the second dir => identical revision (content-addressed).
        s.write_uncommitted(beta_def, canonical.as_bytes()).unwrap();
        assert_eq!(
            s.definition_unit_rev("beta").unwrap(),
            rev_alpha,
            "identical bytes must hash identically across definition dirs"
        );
    }

    /// W5(d): unit hash stability across clone / re-clone / re-init — git blob bytes are stable,
    /// verified via `git cat-file blob HEAD:…` in each repo and independently recomputed hash.
    #[test]
    fn definition_unit_rev_stable_across_clone_reclone_and_reinit_via_git_blob_bytes() {
        let tmp = TempDir::new("clone");
        let src = tmp.path().join("store-src");
        let s = Store::init(&src).unwrap();
        let def_rel = "definitions/demo/definition.toml";
        let ext_rel = "definitions/demo/extract.toml";
        let def_bytes = b"[id]\nname = \"demo\"\nversion = 1\n";
        let ext_bytes = b"[level.default]\nregex = 'x'\n";
        s.write_uncommitted(def_rel, def_bytes).unwrap();
        s.write_uncommitted(ext_rel, ext_bytes).unwrap();
        s.commit_files(&[def_rel, ext_rel], "definition: demo updated", "tester", "seed")
            .unwrap();
        let rev_src = s.definition_unit_rev("demo").unwrap();
        let src_def_blob = git_bytes(&s.path, &["cat-file", "blob", &format!("HEAD:{def_rel}")]).unwrap();
        let src_ext_blob = git_bytes(&s.path, &["cat-file", "blob", &format!("HEAD:{ext_rel}")]).unwrap();
        assert_eq!(src_def_blob, def_bytes);
        assert_eq!(src_ext_blob, ext_bytes);
        assert_eq!(rev_src, unit_rev_of(&src_def_blob, &src_ext_blob));

        let clone_git = |from: &Path, to: &Path| {
            let st = std::process::Command::new("git")
                .arg("clone")
                .arg("-q")
                .arg(from)
                .arg(to)
                .status()
                .expect("spawn git clone");
            assert!(st.success(), "git clone {} -> {} failed: {:?}", from.display(), to.display(), st);
        };

        // Fresh clone (new .git object store + checkout) must keep identical blob bytes/hash.
        let clone1 = tmp.path().join("store-clone1");
        clone_git(&src, &clone1);
        let sc1 = Store::open(&clone1).unwrap();
        let clone1_def_blob = git_bytes(&sc1.path, &["cat-file", "blob", &format!("HEAD:{def_rel}")]).unwrap();
        let clone1_ext_blob = git_bytes(&sc1.path, &["cat-file", "blob", &format!("HEAD:{ext_rel}")]).unwrap();
        assert_eq!(clone1_def_blob, src_def_blob, "git blob bytes stable across clone");
        assert_eq!(clone1_ext_blob, src_ext_blob);
        assert_eq!(sc1.definition_unit_rev("demo").unwrap(), rev_src, "unit hash stable across clone");
        assert_eq!(unit_rev_of(&clone1_def_blob, &clone1_ext_blob), rev_src);

        // Re-clone the clone.
        let clone2 = tmp.path().join("store-clone2");
        clone_git(&clone1, &clone2);
        let sc2 = Store::open(&clone2).unwrap();
        let clone2_def_blob = git_bytes(&sc2.path, &["cat-file", "blob", &format!("HEAD:{def_rel}")]).unwrap();
        let clone2_ext_blob = git_bytes(&sc2.path, &["cat-file", "blob", &format!("HEAD:{ext_rel}")]).unwrap();
        assert_eq!(clone2_def_blob, src_def_blob);
        assert_eq!(clone2_ext_blob, src_ext_blob);
        assert_eq!(sc2.definition_unit_rev("demo").unwrap(), rev_src, "unit hash stable across re-clone");

        // Re-init a fresh repo in temp and commit the same bytes via Store: identical blob bytes/hash.
        let reinit = tmp.path().join("store-reinit");
        let sr = Store::init(&reinit).unwrap();
        sr.write_uncommitted(def_rel, def_bytes).unwrap();
        sr.write_uncommitted(ext_rel, ext_bytes).unwrap();
        sr.commit_files(&[def_rel, ext_rel], "definition: demo updated", "tester", "reinit")
            .unwrap();
        let reinit_def_blob = git_bytes(&sr.path, &["cat-file", "blob", &format!("HEAD:{def_rel}")]).unwrap();
        let reinit_ext_blob = git_bytes(&sr.path, &["cat-file", "blob", &format!("HEAD:{ext_rel}")]).unwrap();
        assert_eq!(reinit_def_blob, src_def_blob, "git blob bytes stable after re-init");
        assert_eq!(reinit_ext_blob, src_ext_blob);
        assert_eq!(sr.definition_unit_rev("demo").unwrap(), rev_src);
        assert_eq!(unit_rev_of(&reinit_def_blob, &reinit_ext_blob), rev_src);
    }

    /// W5(b) + W6: `Lem-Definition` trailer equals the committed-blob unit hash; the private
    /// staged helper (the exact source the trailer reads) sees STAGED index bytes, never the
    /// mutated working tree. The TOCTOU staging drill writes v2 + `git add`, then mutates the
    /// worktree to v3 before any commit: `staged_definition_unit_rev` must name v2 while
    /// `definition_unit_rev` names v3. NOTE: `commit_files` runs `git add` and `git cat-file
    /// :<rel>` synchronously in one call — there is no public API hook to mutate the worktree
    /// between those two calls, so a TOCTOU race through the public commit API is unreachable;
    /// the staged helper contract is pinned directly and commit trailers are cross-checked
    /// against `git cat-file blob HEAD:…` (committed blobs) after commit.
    #[test]
    fn staged_definition_unit_rev_reads_staged_blobs_and_trailer_matches_committed_blobs() {
        let tmp = TempDir::new("stagedunit");
        let s = Store::init(tmp.path()).unwrap();
        let def_rel = "definitions/demo/definition.toml";
        let ext_rel = "definitions/demo/extract.toml";
        let def1 = b"[id]\nname = \"demo\"\nversion = 1\n\n[launch]\nexe = \"a\"\n";
        let ext1 = b"[level.default]\nregex = 'x'\n";
        s.write_uncommitted(def_rel, def1).unwrap();
        s.write_uncommitted(ext_rel, ext1).unwrap();
        let c1 = s
            .commit_files(&[def_rel, ext_rel], "definition: demo updated", "tester", "seed")
            .unwrap();

        // Trailer values must equal the committed blob bytes (staged path), not our input vars.
        let committed_def = git_bytes(&s.path, &["cat-file", "blob", &format!("HEAD:{def_rel}")]).unwrap();
        let committed_ext = git_bytes(&s.path, &["cat-file", "blob", &format!("HEAD:{ext_rel}")]).unwrap();
        assert_eq!(committed_def, def1);
        assert_eq!(committed_ext, ext1);
        let unit1 = unit_rev_of(&committed_def, &committed_ext);
        assert_eq!(s.definition_unit_rev("demo").unwrap(), unit1);
        let body = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body.contains(&format!("Lem-Definition: demo@{unit1}")), "{body}");
        assert_ne!(unit1, sha256_hex(&committed_def)[..16].to_string(), "unit covers extract too");
        for (rel, blob) in [(def_rel, &committed_def), (ext_rel, &committed_ext)] {
            let file_rev = sha256_hex(blob)[..16].to_string();
            assert!(body.contains(&format!("Lem-Revision: {file_rev}")), "{body}");
            assert_eq!(s.staged_revision_of(rel).unwrap(), file_rev);
        }

        // Crafted staging drill: stage v2 blobs, then mutate worktree to v3 BEFORE any commit.
        let def2 = b"[id]\nname = \"demo\"\nversion = 2\n\n[launch]\nexe = \"b\"\n";
        let ext2 = b"[level.default]\nregex = 'y'\n";
        s.write_uncommitted(def_rel, def2).unwrap();
        s.write_uncommitted(ext_rel, ext2).unwrap();
        git(&s.path, &["add", "--", def_rel]).unwrap();
        git(&s.path, &["add", "--", ext_rel]).unwrap();
        let def3 = b"[id]\nname = \"demo\"\nversion = 3\n\n[launch]\nexe = \"c\"\n";
        let ext3 = b"[level.default]\nregex = 'z'\n";
        s.write_uncommitted(def_rel, def3).unwrap();
        s.write_uncommitted(ext_rel, ext3).unwrap();

        // Single-file staged revision already has an equivalent test; extend to the unit hash.
        assert_eq!(s.staged_revision_of(def_rel).unwrap(), sha256_hex(def2)[..16].to_string());
        assert_eq!(s.staged_revision_of(ext_rel).unwrap(), sha256_hex(ext2)[..16].to_string());
        assert_eq!(
            s.staged_definition_unit_rev("demo").unwrap(),
            unit_rev_of(def2, ext2),
            "Lem-Definition trailer source must hash STAGED index blobs, not the mutated worktree"
        );
        assert_eq!(
            s.definition_unit_rev("demo").unwrap(),
            unit_rev_of(def3, ext3),
            "working-tree read names the current worktree bytes"
        );
        assert_ne!(s.staged_definition_unit_rev("demo").unwrap(), s.definition_unit_rev("demo").unwrap());

        // Fail-closed: missing staged definition blob is Err, never a silent empty hash.
        assert!(
            s.staged_definition_unit_rev("absent").is_err(),
            "missing staged definition blob must propagate an error"
        );

        // Normal commit after the drill (git add re-stages worktree v3): the committed blobs and
        // the trailer both name the v3 unit — committed-blob cross-check, not input buffers.
        let c2 = s
            .commit_files(&[def_rel, ext_rel], "definition: demo updated", "tester", "v3")
            .unwrap();
        assert_ne!(c1, c2);
        let committed_def2 = git_bytes(&s.path, &["cat-file", "blob", &format!("HEAD:{def_rel}")]).unwrap();
        let committed_ext2 = git_bytes(&s.path, &["cat-file", "blob", &format!("HEAD:{ext_rel}")]).unwrap();
        assert_eq!(committed_def2, def3);
        assert_eq!(committed_ext2, ext3);
        let body2 = git(&s.path, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body2.contains(&format!(
            "Lem-Definition: demo@{}",
            unit_rev_of(&committed_def2, &committed_ext2)
        )), "{body2}");
    }
}
