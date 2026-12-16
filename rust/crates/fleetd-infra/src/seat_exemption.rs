//! A per-seat off-word: `<seat>=off`, `=0` or `=false` (or `<seat>:<switch>=off|false`) in a words setting, the word that
//! exempts one seat from something every other seat gets. The grammar is here, below every crate that reads or writes
//! one: the settings writer notes an off-word written with no end (fleetd-store), and the seat doctor and the capacity
//! board review each against the ledger row that wrote it (fleetd-seats `exemptions`).
//!
//! 12-12 (meta 42539251): `stop_guard.inbox_seats cred-steward-seat-next=off` and `stop_guard.beacon_seats cred-steward-seat=off,
//! cred-steward-seat-next=off` were written 11-17 because an operator agent polled the lead's rows every 30 s. No operator ran
//! after the gen5 cutover, so the lead could end turns deaf for weeks, and no reader ever held the words to their reason.

/// The setting that bounds how long an off-word written with no `--until` stands before the review reads it RED.
pub const REVIEW_DAYS_KEY: &str = "seats.exemption_review_days";
/// Its shipped default (the catalog row in fleetd-store's shipped_fleet.json says the same; a housekeeping tooth holds
/// the two equal).
pub const DEFAULT_REVIEW_DAYS: f64 = 14.0;
/// The setting naming the mechanisms a reason may rest on (an operator agent, a dispatcher): a reason naming one reads
/// RED when no running user unit and no recorded seat carries that name.
pub const MECHANISMS_KEY: &str = "seats.exemption_mechanisms";
pub const DEFAULT_MECHANISMS: [&str; 2] = ["operator", "dispatcher"];
/// How far back a seat word's passed end still shows on seat health ("lapsed"), and how far ahead a coming one shows
/// ("expiring"): the opposite sign of the same class (meta e947c9cd: the paid Devin seat's `=6:valid_until=2026-12-10`
/// cap lapsed and silently held it to 1 lane for 2 days).
pub const LOOKBACK_DAYS_KEY: &str = "seats.expired_word_lookback_days";
pub const DEFAULT_LOOKBACK_DAYS: f64 = 7.0;
pub const NOTICE_H_KEY: &str = "seats.expiring_word_notice_h";
pub const DEFAULT_NOTICE_H: f64 = 24.0;

/// One off-word, parsed: the seat it names, the value that turns the seat off, and the end the word carries in itself
/// (`:valid_until=<date>`, the subagent-cap grammar), if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffWord {
    pub seat: String,
    pub value: String,
    pub until: Option<String>,
}

const OFF: [&str; 3] = ["off", "0", "false"];

/// The end a word's `:`-parts carry (`valid_until=<instant>` or `until=<instant>`). An instant with a clock time holds
/// `:` itself, so the parts after the key's that carry no `=` are the rest of its instant.
fn embedded_end(rest: &[&str]) -> Option<String> {
    let at = rest.iter().position(|p| p.split_once('=').is_some_and(|(k, _)| matches!(k.trim(), "valid_until" | "until")))?;
    let first = rest[at].split_once('=').map_or("", |(_, v)| v);
    let tail = rest[at + 1..].iter().take_while(|p| !p.contains('='));
    let end = std::iter::once(first).chain(tail.copied()).collect::<Vec<_>>().join(":");
    let end = end.trim();
    (!end.is_empty()).then(|| end.to_string())
}

fn name_ok(name: &str) -> bool {
    !name.is_empty() && name != "*" && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

/// `word` as an off-word, or None. `<seat>=off|0|false[:k=v...]` turns the whole seat off; `<seat>:<switch>=off|false`
/// turns one of its switches off (`0` is not read there: an environment word `<seat>:VAR=0` sets a value, it exempts
/// nothing).
pub fn off_word(word: &str) -> Option<OffWord> {
    let mut parts = word.trim().split(':');
    let head = parts.next()?;
    let rest: Vec<&str> = parts.collect();
    let embedded = || embedded_end(&rest);
    if let Some((name, value)) = head.split_once('=') {
        let value = value.trim().to_ascii_lowercase();
        return (name_ok(name.trim()) && OFF.contains(&value.as_str()))
            .then(|| OffWord { seat: name.trim().to_string(), value, until: embedded() });
    }
    let (switch, value) = rest.first()?.split_once('=')?;
    let value = value.trim().to_ascii_lowercase();
    let lower_switch = !switch.is_empty() && switch.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
    (name_ok(head.trim()) && lower_switch && matches!(value.as_str(), "off" | "false"))
        .then(|| OffWord { seat: head.trim().to_string(), value: format!("{switch}={value}"), until: embedded() })
}

/// A word that carries its own end (`<name>=<value>:valid_until=<date>`, `<name>:...:until=<date>`): the name it is about
/// and that end, or None.
pub fn word_end(word: &str) -> Option<(String, String)> {
    let mut parts = word.trim().split(':');
    let head = parts.next()?;
    let name = head.split('=').next()?.trim();
    let end = embedded_end(&parts.collect::<Vec<_>>())?;
    name_ok(name).then(|| (name.to_string(), end))
}

/// Whether a key's words are seat words by contract (`*_seats`, `*_seat_words`): every word's name is a seat, so an
/// off-word there names a seat even when no record holds it (a Gone seat). Elsewhere a word counts only when its name is
/// a seat the estate knows.
pub fn seat_keyed(key: &str) -> bool {
    key.ends_with("_seats") || key.ends_with("_seat_words")
}

/// The note `fleet settings set` adds when a write introduces off-words with no `--until`: not a refusal, the rule the
/// review will hold them to.
pub fn review_note(key: &str, words: &[String], days: f64) -> String {
    format!(
        "  review: {} in {key} {} no --until; `fleet seat doctor` and the capacity board read an exemption RED once it is \
         older than {REVIEW_DAYS_KEY} ({days} d), or when the seat it names or a seat, unit or mechanism its --because rests \
         on is gone; add --until TIME to give it an end",
        words.join(", "),
        if words.len() == 1 { "carries" } else { "carry" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_words_and_not() {
        let w = off_word("cred-steward-seat-next=off").unwrap();
        assert_eq!((w.seat.as_str(), w.value.as_str(), w.until), ("cred-steward-seat-next", "off", None));
        let w = off_word("pxpipe-pilot=0:valid_until=2026-11-25").unwrap();
        assert_eq!((w.seat.as_str(), w.until.as_deref()), ("pxpipe-pilot", Some("2026-11-25")));
        let w = off_word("lead:auto=off").unwrap();
        assert_eq!((w.seat.as_str(), w.value.as_str()), ("lead", "auto=off"));
        assert_eq!(word_end("seat-x=6:valid_until=2026-12-10"), Some(("seat-x".into(), "2026-12-10".into())));
        assert_eq!(word_end("claude=48"), None);
        assert_eq!(word_end("x=1:valid_until=2027-01-14T08:00:00Z:basis=plan"), Some(("x".into(), "2027-01-14T08:00:00Z".into())));
        for not in ["cred-steward-seat=on", "claude=48", "*=off", "seat-x:CLAUDE_CODE_ATTRIBUTION_HEADER=0", "seat", "=off", "a b=off"] {
            assert_eq!(off_word(not), None, "{not}");
        }
    }
}
