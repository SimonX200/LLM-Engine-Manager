//! §4.4 secrets unit tests moved verbatim out of the inline `mod tests` (T4c). These exercise
//! crate-internal machinery (fd-level `open_nofollow`/`gate_opened_fd`/`read_capped_fd`/
//! `read_gated_file`, `parse_env_file`, the scrub helpers, `probe_resolver`/`desired_env_refs`),
//! so per the migration rules they stay unit tests in `src/internal_tests/`; `use super::*`
//! resolves against `secrets.rs` (the owner).
use super::*;
use crate::test_fixtures::{valid_bundle, TempDir};
use serde_json::json;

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
