//! The one seat-name rule, `patterns.py:4-11` `valid_name`, for every crate (fleetd-seats re-exports it from
//! `record`). It lives here, below fleetd-seats, because crates fleetd-seats itself depends on (fleetd-bones) need it
//! too, and a second copy of the rule in such a crate drifts from this one (12-08: four crates kept their own, two
//! without the `.`/`..` refusal).

/// `patterns.py:4` `SEAT_NAME_PATTERN = r"[A-Za-z0-9._-]{1,64}"`. A name is 1-64 of those, whole.
pub const SEAT_NAME_MAX: usize = 64;

/// `patterns.py:10-11` `valid_name`: a `str` and a full `[A-Za-z0-9._-]{1,64}` match, and never `.` or `..`.
///
/// THE FIRST DOOR. Every seat name reaches a path (`<seats>/<seat>`, `<state>/seats/<seat>.json`, the key dir), so
/// `.` and `..` — the two names in this charset that a path join reads as "here" and "the parent" — are refused HERE,
/// once, rather than at each join (12-08: `fleet seat add ..` passed this check and its seat dir was the seats root's
/// parent). gen3 refused them only at later doors (isolation `__init__.py:106`, `bindings.py:93`), so a name could
/// pass `add` and fail at start; no seat can legitimately hold either. The rest is `patterns.py` whole: `-`, `...`,
/// a leading `.`/`_`/`-` stay valid, an empty string does not, so a name gen3 accepts is never refused for length or
/// charset by this rule.
pub fn valid_name(seat: &str) -> bool {
    if matches!(seat, "." | "..") {
        return false;
    }
    (1..=SEAT_NAME_MAX).contains(&seat.len())
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// gen3 `fleetd/seats/register.py` `valid_name`, the registered seat's narrower grammar: lowercase `[a-z0-9._-]`,
/// 1-64, a letter or digit first, never `..`. A name that heads a child's argv or a proxy log path (proxywatch,
/// proxyanswers) takes this one: a leading `-` would read as an option (security audit 7, `--evil`). It lives beside
/// the one rule so the two gen3 grammars have one home, never a private copy per crate.
pub fn valid_registered_name(seat: &str) -> bool {
    let b = seat.as_bytes();
    valid_name(seat)
        && !seat.contains("..")
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::{valid_name, valid_registered_name};

    #[test]
    fn a_registered_name_starts_with_a_letter_or_digit_and_is_lowercase() {
        for ok in ["a", "seat-a_1", "9x", "a.b"] {
            assert!(valid_registered_name(ok), "{ok:?}");
        }
        for bad in ["--evil", "-x", ".hidden", "_x", "Seat", "a..b", ".", ""] {
            assert!(!valid_registered_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_rule_refuses_the_two_path_words_and_keeps_every_gen3_name() {
        for ok in ["a", "a.b", ".hidden-ok", "-x", "_", "...", "a..b", "Seat-A_1", &"x".repeat(64)] {
            assert!(valid_name(ok), "{ok:?}");
        }
        for bad in ["", ".", "..", "a/b", "../x", "a b", "é", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
