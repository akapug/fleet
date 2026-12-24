
pub const SEAT_NAME_MAX: usize = 64;

pub fn valid_name(seat: &str) -> bool {
    if matches!(seat, "." | "..") {
        return false;
    }
    (1..=SEAT_NAME_MAX).contains(&seat.len())
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn valid_registered_name(seat: &str) -> bool {
    let b = seat.as_bytes();
    valid_name(seat)
        && !seat.contains("..")
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.'))
}

/// The restart door's list of a seat's helpers, `<seat>.helpers.json`: it stands beside the record and is none.
pub const HELPERS_FILE: &str = ".helpers.json";

/// The seat a file of the records folder (`<state>/seats`) is the record of, by its file name; None for every other
/// file there. Whoever lists that folder asks here, or a list beside a record reads as a second seat of that name
/// with no home.
pub fn record_of(file: &str) -> Option<&str> {
    file.strip_suffix(".json").filter(|_| !file.ends_with(HELPERS_FILE))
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
    fn the_rule_refuses_the_two_path_words_and_keeps_valid_seat_names() {
        for ok in ["a", "a.b", ".hidden-ok", "-x", "_", "...", "a..b", "Seat-A_1", &"x".repeat(64)] {
            assert!(valid_name(ok), "{ok:?}");
        }
        for bad in ["", ".", "..", "a/b", "../x", "a b", "é", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
