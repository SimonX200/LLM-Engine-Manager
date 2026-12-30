//! §4.4 secrets — integration tests moved verbatim out of `src/secrets.rs`'s inline `mod tests`
//! (T4c). They use only the public resolver surface + shared fixtures, so they live in the
//! crate's `tests/` directory (cargo-test harness `secrets`).

use lem_bridge::secrets::{
    resolve_env, secret_mode_ok, SecretError, SecretResolver, MAX_SECRET_BYTES,
};
use lem_bridge::test_fixtures::TempDir;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn secret_err(e: Box<dyn std::error::Error>) -> SecretError {
    match e.downcast::<SecretError>() {
        Ok(b) => *b,
        Err(other) => panic!("expected SecretError, got {other}"),
    }
}

fn write_with_mode(path: &Path, content: &str, mode: u32) {
    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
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

/// T4 hardening (mutation-gap closure, review M13 follow-up): a referenced secret whose
/// `..data/<name>` target is MISSING (dangling symlink — the projected-volume dir was never
/// populated) must be the ERROR class (`secret_escape` at canonicalization), NEVER a
/// missing/waiting ref (§4.4: only a genuinely ABSENT file waits). Pinned at both doors:
/// the fail-closed dir scan at open, and resolve-time containment for a symlink planted
/// AFTER a clean open.
#[test]
fn k8s_broken_data_symlink_is_error_class_never_missing() {
    let tmp = TempDir::new("sec-k8s-broken");
    let dir = tmp.path().join("secrets");
    fs::create_dir_all(&dir).unwrap();
    // api_key -> ..data/api_key with ..data ABSENT (dangling)
    symlink(&dir.join("..data/api_key"), dir.join("api_key")).unwrap();

    // open with the declared name: the scan canonicalizes the non-dot entry → dangling →
    // secret_escape (NOT missing_secret)
    let e = secret_err(SecretResolver::open(&dir, Some("api_key")).unwrap_err());
    assert_eq!(e.code(), "secret_escape", "{e}");
    assert_ne!(e.code(), "missing_secret", "a dangling ref must never wait");
    // open without a declared name: the dir scan hits the same dangling entry
    let e2 = secret_err(SecretResolver::open(&dir, None).unwrap_err());
    assert_eq!(e2.code(), "secret_escape", "{e2}");

    // and a dangling ref PLANTED AFTER a clean open: resolve-time containment catches it —
    // still the error class, never the missing/waiting channel
    let dir2 = tmp.path().join("secrets2");
    fs::create_dir_all(&dir2).unwrap();
    let mut r = SecretResolver::open(&dir2, None).unwrap();
    symlink(&dir2.join("..data/api_key"), dir2.join("api_key")).unwrap();
    let e3 = r
        .resolve_env(&env_map(&[("API_KEY", "secret:api_key")]))
        .unwrap_err();
    assert_eq!(e3.code(), "secret_escape", "{e3}");
    assert!(
        !e3.message.contains("missing"),
        "the escape error must not ride the missing channel: {e3:?}"
    );
}
