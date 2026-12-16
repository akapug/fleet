//! gen3's recipient identity (fleetd/chatread/names.py _canonical_recipient, recipient_matches, names_match): an exact
//! seat token, @-stripped and casefolded. Never substring or slug equality.

/// names.py MAX_BYTES: the delivery clip, in UTF-8 bytes.
pub const MAX_BYTES: usize = 200;

/// names.py PEER_HEADER: the fixed words a delivered row from a seat carries at the head of its body (litany round 2,
/// decision 20). `doorbell._headline` reads past them by these exact bytes.
pub const PEER_HEADER: &str = "(a peer seat, not the owner) ";
/// names.py SERVICE_HEADER: the same, for a row from a fleet subsystem label rather than a person or a seat.
pub const SERVICE_HEADER: &str = "(a fleet service, not the owner) ";

/// names.py _SEAT_TOKEN: `[A-Za-z0-9._-]{1,64}`, what an @mention can say.
pub fn is_seat_token(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// names.py _canonical_recipient's value: the casefolded token, or None when it is no exact seat token.
pub fn canonical(value: &str) -> Option<String> {
    let v = value.trim().trim_start_matches('@');
    is_seat_token(v).then(|| v.to_lowercase())
}

/// names.py recipient_matches.
pub fn recipient_matches(left: &str, right: &str) -> bool {
    matches!((canonical(left), canonical(right)), (Some(a), Some(b)) if a == b)
}

/// names.py names_match.
pub fn names_match<'a>(value: &str, names: impl IntoIterator<Item = &'a String>) -> bool {
    names.into_iter().any(|n| recipient_matches(value, n))
}

/// names.py _seat_label: laundered, trimmed and clipped to 80 bytes on a code point boundary with "…".
pub fn seat_label(s: &str) -> String { clip(crate::render::launder(s).trim(), 80) }

/// names.py _clip.
pub fn clip(s: &str, cap: usize) -> String {
    if s.len() <= cap { return s.to_string(); }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) { end -= 1; }
    format!("{}…", &s[..end])
}

/// names.py _scrub_cut: `(clip(launder(s), cap), cut)` where `cut` says whether this is not all of `launder(s)`. Only
/// the prefix the clip keeps is laundered: a view showing `cap` bytes of a 55 KB body paid for the whole body before
/// (11-08, the inbox past fleetc's 2 s deadline). `launder` drops characters one by one, so a prefix launders to a
/// prefix of the whole: once a prefix launders past `cap` + 3 bytes (the clip's "…" included) the clip reads nothing
/// after it, and the answer is the whole one, byte for byte.
pub fn scrub_cut(s: &str, cap: usize) -> (String, bool) {
    let chars: Vec<char> = s.chars().collect();
    let mut take = cap.saturating_add(4);
    while take < chars.len() {
        let head = crate::render::launder(&chars[..take].iter().collect::<String>());
        if head.len() > cap + 3 { return (clip(&head, cap), true); }
        take = take.saturating_mul(2);
    }
    let whole = crate::render::launder(s);
    let shown = clip(&whole, cap);
    let cut = shown != whole;
    (shown, cut)
}

/// names.py _row_text: a row's text as a line a seat reads — clipped to `cap` bytes, and a clip SAYS it is cut and
/// names the exact command that prints the row whole. The marker is RESERVED inside `cap`, so a cut row's envelope does
/// not grow; a row that fits is returned untouched, so no short row grows at all. A bare "…" read as the row's own
/// ending (owner 11-22: three rows in one night, each needing a second exchange to learn the text continued).
pub fn row_text(s: &str, rid: Option<&str>, cap: usize) -> String {
    let (shown, cut) = scrub_cut(s, cap);
    if !cut { return shown; }
    let suffix = match rid.filter(|r| !r.is_empty()) {
        Some(r) => format!(" [{}]", crate::render::whole_command(r)),
        None => " [id unavailable]".to_string(),
    };
    let room = cap.saturating_sub(suffix.len() + "…".len());
    format!("{}{suffix}", if room == 0 { shown } else { scrub_cut(s, room).0 })
}

/// names.py _sentence_safe: a value fit for one line of a stderr sentence (`_scrub(str(value))`, laundered).
pub fn sentence_safe(value: &str) -> String { crate::render::launder(value) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_is_difflibs_nearest() {
        let names = vec!["fleet-claude".to_string(), "seat-b".to_string(), "seat-a".to_string()];
        assert_eq!(fleetd_infra::argv::suggest("seat-c", &names), " — did you mean 'seat-b'?");
        assert_eq!(fleetd_infra::argv::suggest("zzzz", &names), "");
        assert_eq!(fleetd_infra::argv::suggest("claude", &names), " — did you mean 'fleet-claude'?");
    }

    #[test]
    fn scrub_cut_launders_only_the_prefix_and_clips_on_a_codepoint() {
        // gen3 run 2026-12-03: names._scrub_cut("a"*500, 200) -> 200 'a's + "…", cut True.
        let (shown, cut) = scrub_cut(&"a".repeat(500), 200);
        assert_eq!(shown.chars().count(), 201, "200 kept bytes and the ellipsis");
        assert!(shown.ends_with('…') && cut);
        // A body under the cap is returned untouched, and `cut` is false (positive control for the short-row path).
        let (short, cut) = scrub_cut("ta\u{1b}b", 200);
        assert_eq!(short, "tab", "launder drops the ESC");
        assert!(!cut);
        // A cut ends on a codepoint boundary, never inside one (names.py _clip's `(enc[end] & 0xC0) == 0x80` walk).
        let (wide, cut) = scrub_cut(&"\u{00e9}".repeat(150), 200);
        assert!(cut && wide.ends_with('…') && wide.chars().count() == 101);
    }

    #[test]
    fn row_text_reserves_the_read_command_inside_the_cap() {
        // gen3 run 2026-12-03: names._row_text("z"*500, "deadbeefcafe", 200) is 199 bytes + " [fleet chat read --id deadbeefcafe --full]".
        let long = row_text(&"z".repeat(500), Some("deadbeefcafe"), 200);
        assert!(long.ends_with("… [fleet chat read --id deadbeefcafe --full]"));
        // No id: the marker says the id is unavailable, never a bare "…".
        let noid = row_text(&"z".repeat(500), None, 200);
        assert!(noid.ends_with("… [id unavailable]"));
        // A row that fits is not touched at all (no marker, no ellipsis): the whole row keeps its exact bytes.
        assert_eq!(row_text("hello there", Some("x"), 200), "hello there");
    }
}
