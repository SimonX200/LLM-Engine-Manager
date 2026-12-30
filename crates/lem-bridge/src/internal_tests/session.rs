//! §6 line-cap unit test moved verbatim out of the former `lib.rs` inline `mod tests` (T4c).
//! `cap_line` is crate-internal ingest machinery, so this stays a unit test in
//! `src/internal_tests/`; `use super::*` resolves against `session.rs` (the owner).
use super::*;

#[test]
fn cap_line_is_byte_based_and_utf8_safe() {
    // exactly at the cap → no marker
    let (trunc, out) = cap_line(&"x".repeat(100), 100);
    assert!(!trunc);
    assert_eq!(out, "x".repeat(100));
    // cap + 1 → marker with N = 1 byte removed
    let (trunc, out) = cap_line(&"x".repeat(101), 100);
    assert!(trunc);
    assert_eq!(out, format!("{} [truncated 1 bytes]", "x".repeat(100)));
    // multibyte: 60 × "é" = 120 bytes, cap 100 → cut on a char boundary, N byte-correct
    let s = "é".repeat(60);
    assert_eq!(s.len(), 120);
    let (trunc, out) = cap_line(&s, 100);
    assert!(trunc);
    let cut = out.strip_suffix(" [truncated 20 bytes]").expect("byte-correct marker");
    assert_eq!(cut.len(), 100);
    assert_eq!(cut.chars().count(), 50);
    assert!(cut.chars().all(|c| c == 'é'));
    // a cap landing mid-character snaps down to the boundary below (101 → 100)
    let (trunc, out) = cap_line(&s, 101);
    assert!(trunc);
    let cut = out.strip_suffix(" [truncated 20 bytes]").expect("boundary snap-down");
    assert_eq!(cut.len(), 100);
}
