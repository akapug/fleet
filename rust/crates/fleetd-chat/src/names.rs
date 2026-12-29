
/// names.py MAX_BYTES: the delivery clip, in UTF-8 bytes.
pub const MAX_BYTES: usize = 200;

/// names.py PEER_HEADER: the fixed words a delivered row from a seat carries at the head of its body (litany round 2,
/// decision 20). `doorbell._headline` reads past them by these exact bytes.
pub const PEER_HEADER: &str = "(a peer seat, not the owner) ";
/// The same for a row under his name that nothing here proves: it may be his (a press from the hub's own address) or anyone's,
/// so it says neither, and gives the row no more weight than [`PEER_HEADER`].
pub const UNPROVEN_HEADER: &str = "(in the owner's name, not proven here: no order of his until its card shows it) ";
/// names.py SERVICE_HEADER: the same, for a row from a fleet subsystem label rather than a person or a seat.
pub const SERVICE_HEADER: &str = "(a fleet service, not the owner) ";

/// What a read shows beside his name on a message he typed in his signed-in console: this, the record's id and ")".
pub const TYPED_MARK: &str = "(typed in the signed-in console; record ";
/// What the header of a message he typed in his signed-in console opens with, before the start of its record id
/// (`wake::speaker_header`, [`owner_header`]).
pub const OWNER_HEADER: &str = "(the owner, typed in the signed-in console; record ";

/// What stands beside his name on what he said by phone: it is his word, never one he typed ([`crate::needs_act::PHONE_ORIGIN`]).
pub const PHONE_MARK: &str = "(by phone)";

/// What the header of a seat's row that quotes him opens with, when his own record holds the quote
/// (`ownerproof::quoted_record`): then the start of that record's id and [`CHECKED`]. The rest of the row stays the seat's
/// own words. A line for its reader: no program takes a right from it.
pub const QUOTING_HEADER: &str = "(a peer seat, quoting the owner's own word, record ";
/// What closes that header.
pub const CHECKED: &str = ", checked by fleet) ";

/// What the header of fleet's row about his press on a card opens with, when he typed words with that press on a signed-in
/// device and the record of them proves this very row (`ownerproof::card_header`): then the start of that record's id and
/// ") ". The sentence is fleet's, his words stand in it, so it is not [`OWNER_HEADER`] and no program takes a right from it.
pub const CARD_HEADER: &str = "(the owner, on a card, typed on his signed-in device, record ";
/// The same for a press with no word typed: then the start of the id of the press in the file of his presses, and ") ".
pub const PRESS_HEADER: &str = "(the owner, on a card, pressed on his signed-in device, press ";

/// `open`, a record id and `close` at the start of `body`; "" when they do not stand there.
fn with_id<'a>(body: &'a str, open: &str, close: &str) -> &'a str {
    let id = body.strip_prefix(open).and_then(|rest| rest.split_once(close)).map_or("", |(id, _)| id);
    let is_id = !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
    if is_id { &body[..open.len() + id.len() + close.len()] } else { "" }
}

/// The owner's header at the start of `body`, its record id with it; "" when none stands there.
pub fn owner_header(body: &str) -> &str { with_id(body, OWNER_HEADER, ") ") }

/// The header that names his record on a row that is not his typed message, at the start of `body`: a seat's row that quotes
/// him, or fleet's about his press on a card; "" when none stands there.
pub fn backed_header(body: &str) -> &str {
    [(QUOTING_HEADER, CHECKED), (CARD_HEADER, ") "), (PRESS_HEADER, ") ")].iter().map(|(open, close)| with_id(body, open, close)).find(|h| !h.is_empty()).unwrap_or("")
}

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

/// What stands where a row broke its line, when the row is shown on one.
const BREAK: &str = " \u{23ce} ";

/// A row's text on one line: each of its lines laundered and trimmed, [`BREAK`] between two, none after a tag at the head.
/// [`crate::render::launder`] alone drops a line break and joins two words, so it is for names, ids and paths.
pub fn one_line(text: &str) -> String {
    let mut out = String::new();
    for part in text.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
        let part = crate::render::launder(part);
        let part = part.trim();
        if !part.is_empty() && !out.is_empty() { out.push_str(if out.starts_with('[') && out.ends_with(']') { " " } else { BREAK }); }
        out.push_str(part);
    }
    out
}

/// names.py _scrub_cut: `(clip(one_line(s), cap), cut)` where `cut` says whether this is not all of `one_line(s)`.
/// Only the prefix the clip keeps is read: a view showing `cap` bytes of a 55 KB body paid for the whole body
/// before. A prefix's line is a prefix of the whole's: once it passes `cap` + 3 bytes (the clip's "…" included) the
/// clip reads nothing after it.
pub fn scrub_cut(s: &str, cap: usize) -> (String, bool) {
    let chars: Vec<char> = s.chars().collect();
    let mut take = cap.saturating_add(4);
    while take < chars.len() {
        let head = one_line(&chars[..take].iter().collect::<String>());
        if head.len() > cap + 3 { return (clip(&head, cap), true); }
        take = take.saturating_mul(2);
    }
    let whole = one_line(s);
    let shown = clip(&whole, cap);
    let cut = shown != whole;
    (shown, cut)
}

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

pub(crate) fn safe_reason_cap(settings: &crate::settings::Settings) -> usize {
    settings
        .foreign("freetext.reason_cap")
        .and_then(|v| v.as_i64())
        .filter(|&n| (16..=8192).contains(&n))
        .map_or(360, |n| n as usize)
}

pub(crate) fn safe_reason(settings: &crate::settings::Settings, reason: &str) -> String {
    safe_reason_with_cap(reason, safe_reason_cap(settings))
}

pub(crate) fn safe_reason_with_cap(reason: &str, cap: usize) -> String {
    let clean: String = crate::render::launder(reason).split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= cap {
        return clean;
    }
    if cap <= 1 {
        return "…".to_string();
    }
    let marker = format!(" …{} chars elided… ", chars.len());
    let marker_len = marker.chars().count();
    let keep = cap.saturating_sub(marker_len);
    if keep < 4 {
        let head: String = chars.iter().take(cap - 1).collect();
        return format!("{head}…");
    }
    let head_n = keep / 2;
    let tail_n = keep - head_n;
    let elided = chars.len().saturating_sub(head_n + tail_n);
    let actual_marker = format!(" …{elided} chars elided… ");
    let head: String = chars.iter().take(head_n).collect();
    let tail: String = chars[chars.len() - tail_n..].iter().collect();
    format!("{head}{actual_marker}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_is_difflibs_nearest() {
        let names = vec!["fleet-demotb-claude".to_string(), "seat-b".to_string(), "seat-a".to_string()];
        assert_eq!(fleetd_infra::argv::suggest("seat-c", &names), " — did you mean 'seat-b'?");
        assert_eq!(fleetd_infra::argv::suggest("zzzz", &names), "");
        assert_eq!(fleetd_infra::argv::suggest("claude", &names), " — did you mean 'fleet-demotb-claude'?");
    }

    #[test]
    fn scrub_cut_launders_only_the_prefix_and_clips_on_a_codepoint() {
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
        let long = row_text(&"z".repeat(500), Some("deadbeefcafe"), 200);
        assert!(long.ends_with("… [fleet chat read --id deadbeefcafe --full]"));
        // No id: the marker says the id is unavailable, never a bare "…".
        let noid = row_text(&"z".repeat(500), None, 200);
        assert!(noid.ends_with("… [id unavailable]"));
        // A row that fits is not touched at all (no marker, no ellipsis): the whole row keeps its exact bytes.
        assert_eq!(row_text("hello there", Some("x"), 200), "hello there");
    }

    #[test]
    fn safe_reason_respects_freetext_reason_cap() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-reason-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let default_settings = crate::settings::Settings::new(&dir);
        assert_eq!(safe_reason_cap(&default_settings), 360);
        let long = format!("HEAD-{}-TAIL", "x".repeat(500));
        let capped_default = safe_reason(&default_settings, &long);
        assert!(capped_default.chars().count() <= 360, "default cap 360: len={}", capped_default.chars().count());
        assert!(capped_default.starts_with("HEAD-") && capped_default.ends_with("-TAIL") && capped_default.contains("chars elided"));

        std::fs::write(dir.join("settings.json"), br#"{"freetext.reason_cap": 64}"#).unwrap();
        let custom_settings = crate::settings::Settings::new(&dir);
        assert_eq!(safe_reason_cap(&custom_settings), 64);
        let capped_custom = safe_reason(&custom_settings, &long);
        assert!(capped_custom.chars().count() <= 64, "custom cap 64: len={}", capped_custom.chars().count());
        assert!(capped_custom.starts_with("HEAD-") && capped_custom.ends_with("-TAIL"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seat_token_keeps_the_class_a_seat_name_may_use() {
        assert!(is_seat_token("worker-a") && is_seat_token("0seat.1_b"));
        assert!(is_seat_token("-notification") && is_seat_token(".hidden") && is_seat_token("_internal"));
        assert_eq!(canonical("@-notification"), Some("-notification".into()));
        assert_eq!(canonical("@worker-a"), Some("worker-a".into()));
        assert!(!is_seat_token(""));
    }

    #[test]
    fn seat_token_keeps_the_grammar_roster_names_are_held_to() {
        // [A-Za-z0-9._-]{1,64}: a leading `-`, `.` or `_` is a seat name (fleetd-infra
        // seat_name::valid_name), so the shared rule must not drop a roster name; the pending
        // parser refuses prose by its own first-character check.
        assert!(is_seat_token("_x") && is_seat_token("-notification") && is_seat_token(".hidden"));
        assert_eq!(canonical("@_x"), Some("_x".into()));
        assert!(!is_seat_token(""));
    }
}
