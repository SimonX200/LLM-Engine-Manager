//! lem-store tests — integration tests moved verbatim out of the inline `mod tests` (T4c).
//! They use only the public store surface (init/commit/index/artifact), so they live in the
//! crate's `tests/` directory (cargo-test harness `store`). Test bodies are unchanged; only the
//! `use` header is re-pointed at the public crate paths.
use lem_proto::sha256_hex;
use lem_store::*;
use serde_json::json;
use std::path::{Path, PathBuf};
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
