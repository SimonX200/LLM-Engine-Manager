//! lem-store — git + artifact access (§4.1, §5). Spike-grade: shells out to the `git` binary
//! (§18; the product uses gix/libgit later — the *contract* here is what matters: every mutation
//! is one commit, revisions are content-addressed, artifacts are sha256-named, git never holds
//! raw log bytes (§5.3)).
use lem_proto::{now_utc, sha256_hex};
use std::path::{Path, PathBuf};
use std::process::Command;

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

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
    /// (one per committed file, the same value `revision_of` reports, so a commit can never
    /// misname its bytes) plus `Lem-Definition: <name>@<rev>` for definition commits.
    pub fn commit_files(&self, rels: &[&str], msg: &str, actor: &str, reason: &str) -> R<String> {
        for rel in rels {
            git(&self.path, &["add", "--", rel])?;
        }
        let mut full = format!(
            "{msg}\n\nactor: {actor}\nreason: {reason}\nLem-Actor: {actor}\nLem-Date: {}",
            now_utc()
        );
        for rel in rels {
            full.push_str(&format!("\nLem-Revision: {}", self.revision_of(rel)?));
        }
        if let Some(name) = definition_name(rels) {
            let drel = format!("definitions/{name}/definition.toml");
            if self.exists(&drel) {
                full.push_str(&format!("\nLem-Definition: {name}@{}", self.revision_of(&drel)?));
            }
        }
        git(&self.path, &["commit", "--allow-empty", "-m", &full])?;
        let sha = git(&self.path, &["rev-parse", "--short=16", "HEAD"])?;
        Ok(sha)
    }

    /// revision id of a file's content (§5: `Lem-Revision: <16 hex>`) — content-addressed so it
    /// is stable, diffable and cannot lie about which bytes it names.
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
        assert!(
            body.lines().any(|l| l.starts_with("Lem-Date: ") && l.ends_with('Z') && l.len() >= 30),
            "missing Lem-Date trailer: {body}"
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
        s.write_uncommitted(def, b"[id]\nname = \"demo\"\nversion = 1\n").unwrap();
        s.write_uncommitted(ext, b"[level.default]\nregex = 'x'\n").unwrap();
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
        assert!(body.contains(&format!("Lem-Revision: {def_rev}")), "{body}");
        assert!(body.contains(&format!("Lem-Revision: {ext_rev}")), "{body}");
        assert!(body.contains(&format!("Lem-Definition: demo@{def_rev}")), "{body}");
        assert!(body.contains("actor: tester") && body.contains("reason: seed definition"));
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

    #[test]
    fn artifact_immutable_and_named_by_hash() {
        let tmp = TempDir::new("artifact");
        let dir = tmp.path().join("artifacts");
        let sha = put_artifact(&dir, b"hello world\n").unwrap();
        assert_eq!(sha, sha256_hex(b"hello world\n"));
        let again = put_artifact(&dir, b"hello world\n").unwrap();
        assert_eq!(sha, again);
        assert!(artifact_path(&dir, &sha).exists());
    }
}
