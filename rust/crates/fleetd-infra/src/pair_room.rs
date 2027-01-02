
/// How every pair's room begins.
pub const PREFIX: &str = "meld-0-standing-";
/// The longest room name that keeps both names whole, and what is kept of each in a longer one.
const WHOLE: usize = 60;
const PART: usize = 14;

/// `_ROOM.fullmatch`: `meld-0-standing-[a-z0-9-]{1,44}`.
pub fn is_pair_room(room: &str) -> bool {
    room.strip_prefix(PREFIX).is_some_and(|rest| (1..=WHOLE - PREFIX.len()).contains(&rest.len()) && rest.chars().all(plain))
}

fn plain(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
}

fn part(folded: &str) -> String {
    let kept: String = folded.chars().map(|c| if plain(c) { c } else { '-' }).collect();
    Some(kept.trim_matches('-')).filter(|p| !p.is_empty()).unwrap_or("seat").to_owned()
}

/// The room of the pair {a, b}, in either order and in any case: a seat's name is one name however it is typed. A pair
/// whose names do not fit whole, or hold another sign, is told apart by a digest of both.
pub fn room_for(a: &str, b: &str) -> String {
    let mut pair = [a.to_lowercase(), b.to_lowercase()];
    pair.sort();
    let parts = [part(&pair[0]), part(&pair[1])];
    let name = format!("{PREFIX}{}", parts.join("-"));
    if parts == pair && name.len() <= WHOLE {
        return name;
    }
    let cut = |p: &str| p.chars().take(PART).collect::<String>().trim_matches('-').to_owned();
    format!("{PREFIX}{}-{}-{}", cut(&parts[0]), cut(&parts[1]), crate::crypto::blake2b_hex(pair.join("\n").as_bytes(), 4))
}

pub fn may_hold(room: &str, name: &str) -> bool {
    let Some(rest) = room.strip_prefix(PREFIX) else { return false };
    let edge = |rest: &str, n: &str| rest.strip_prefix(n).is_some_and(|r| r.starts_with('-')) || rest.strip_suffix(n).is_some_and(|r| r.ends_with('-'));
    let whole = part(&name.to_lowercase());
    let cut = whole.chars().take(PART).collect::<String>();
    edge(rest, &whole)
        || rest
            .rsplit_once('-')
            .filter(|(_, digest)| digest.len() == 8 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
            .is_some_and(|(names, _)| edge(names, cut.trim_matches('-')))
}

/// The room of the pair whose two names `room` holds the other way round, typed by hand; None when it is any other room,
/// or a pair's own.
pub fn turned<'a>(room: &str, seats: impl Iterator<Item = &'a String> + Clone) -> Option<String> {
    let rest = room.strip_prefix(PREFIX).filter(|_| is_pair_room(room))?;
    let mut found = None;
    for a in seats.clone() {
        let Some(other) = rest.strip_prefix(a.to_lowercase().as_str()).and_then(|r| r.strip_prefix('-')) else { continue };
        for b in seats.clone().filter(|b| b.to_lowercase() == other) {
            let right = room_for(a, b);
            if right == room { return None; }
            found = Some(right);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: lost-data: two copies of this name made two rooms for one pair, and what was said in one was not heard
    #[test]
    fn a_pair_has_one_room_in_any_order_and_case_and_the_stored_names_stand() {
        assert_eq!(room_for("seat-b", "Seat-A"), "meld-0-standing-seat-a-seat-b");
        assert_eq!(room_for("Another-Operator-Seat", "a-sibling-project-claude"), "meld-0-standing-a-sibling-proj-another-operat-e6329ef9");
        assert_ne!(room_for("seat_a", "seat-b"), room_for("seat-a", "seat-b"));
        for (a, b) in [("seat-b", "Seat-A"), ("Another-Operator-Seat", "a-sibling-project-claude"), ("seat_a", "seat-b")] {
            let room = room_for(a, b);
            assert!(may_hold(&room, a) && may_hold(&room, b), "{room} is the room of {a} and {b}");
            assert!(!may_hold(&room, "third") && !may_hold(&room, "sibling"), "{room}");
        }
        let seats = ["seat-b".to_owned(), "seat-a".to_owned(), "b".to_owned()];
        let turn = |room: &str| turned(room, seats.iter());
        assert_eq!(turn("meld-0-standing-seat-b-seat-a").as_deref(), Some("meld-0-standing-seat-a-seat-b"));
        assert_eq!(turn("meld-0-standing-seat-a-seat-b"), None);
        assert_eq!(turn("meld-0-standing-seat-b-nobody"), None);
        assert_eq!(turn("ops"), None);
    }
}
