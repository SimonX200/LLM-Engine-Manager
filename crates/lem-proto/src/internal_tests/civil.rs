//! lem-proto internal unit test moved verbatim out of the inline `mod tests` (T4c).
//! `civil_roundtrip_epoch_and_edge_dates` exercises the crate-internal `civil_from_days`, so
//! per the migration rules it stays a unit test in `src/internal_tests/`; `use super::*`
//! resolves against the crate root (the owner declared this module).
use super::*;

const TEST_DEF_REV: &str = "0123456789abcdef";

/// Inverse of `civil_from_days` (Howard Hinnant, public domain) — test-only helper so
/// assertions are independent of the implementation under test.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[test]
fn civil_roundtrip_epoch_and_edge_dates() {
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    assert_eq!(civil_from_days(-1), (1969, 12, 31)); // pre-epoch
    assert_eq!(civil_from_days(11016), (2000, 2, 29)); // leap day
    assert_eq!(civil_from_days(20816), (2026, 12, 29));
    for (y, m, d, known_days) in [
        (1969, 12, 31, -1),
        (1970, 1, 1, 0),
        (2000, 2, 29, 11016),
        (2026, 12, 29, 20816),
    ] {
        assert_eq!(days_from_civil(y, m, d), known_days);
        assert_eq!(civil_from_days(known_days), (y, m as u32, d as u32));
    }
}
