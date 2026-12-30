//! lem-store internal unit tests moved verbatim out of the inline `mod tests` (T4c). These
//! exercise crate-internal git plumbing (`git`/`git_bytes`, `staged_blob_exists`,
//! `staged_definition_unit_rev`), so per the migration rules they stay unit tests in
//! `src/internal_tests/`; `use super::*` resolves against the crate root (the owner).
use super::*;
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
