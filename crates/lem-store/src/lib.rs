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
    #[test]
    fn commit_per_mutation_and_revision_stability() {
        let dir = std::env::temp_dir().join(format!("lem-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::init(&dir).unwrap();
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
        // identical content = identical revision (stable ids)
        assert_eq!(r2.clone(), s.revision_of("bridges/b1/desired.toml").unwrap());
        assert_eq!(s.bridges(), vec!["b1".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn artifact_immutable_and_named_by_hash() {
        let dir = std::env::temp_dir().join(format!("lem-art-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sha = put_artifact(&dir, b"hello world\n").unwrap();
        assert_eq!(sha, sha256_hex(b"hello world\n"));
        let again = put_artifact(&dir, b"hello world\n").unwrap();
        assert_eq!(sha, again);
        assert!(artifact_path(&dir, &sha).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
