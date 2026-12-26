
use super::meeting;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

pub const TOPICS: [&str; 5] = ["design", "diagnosis", "land-review", "ops", "research"];
pub const MARKER: &str = "DIAGNOSIS";
/// The blind round's entry window, read once at the invite (`converge.setting_window`).
pub const SETTING_WINDOW: &str = "meld.converge_entry_window_s";
pub const WINDOW_MIN_S: i64 = 60;
pub const WINDOW_MAX_S: i64 = 86_400;
pub const SENDER: &str = meeting::WAKE_SENDER;

/// Parse `--blind-window` (`60..=86400` seconds, optionally suffixed `s`, `m`, or `h`).
pub fn parse_blind_window(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let (digits, scale) = if let Some(d) = s.strip_suffix('s') {
        (d, 1i64)
    } else if let Some(d) = s.strip_suffix('m') {
        (d, 60i64)
    } else if let Some(d) = s.strip_suffix('h') {
        (d, 3600i64)
    } else {
        (s, 1i64)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = digits.parse::<i64>().ok()?.checked_mul(scale)?;
    (WINDOW_MIN_S..=WINDOW_MAX_S).contains(&secs).then_some(secs)
}

/// `is_converge(seed)` — the seed's NORMS stamp carries group 7.
pub fn is_converge(seed: &str) -> bool { meeting::norms_search(seed).and_then(|m| m.converge).is_some() }

/// `blind_window(seed)` — seconds of the `blind:<n>s` stamp, else None.
pub fn blind_window(seed: &str) -> Option<i64> {
    meeting::norms_search(seed)?.converge?.strip_prefix("blind:")?.strip_suffix('s')?.parse().ok()
}

/// `topic(seed)` — `(?:^|\s)topic=([a-z-]+)(?=\s|\Z)`, whitelisted.
pub fn topic(seed: &str) -> &'static str {
    seed.split_whitespace().filter_map(|tok| tok.strip_prefix("topic="))
        .find(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
        .and_then(|v| TOPICS.iter().find(|t| **t == v).copied()).unwrap_or("UNKNOWN")
}

fn is_seat_byte(b: u8) -> bool { b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-') }

/// Parse leading `[MELD e:<digits>]` and return `(digits, rest)`.
fn split_meld_tag(s: &str) -> Option<(&str, &str)> {
    let after = s.strip_prefix("[MELD e:")?;
    let n = after.bytes().take_while(u8::is_ascii_digit).count();
    after[n..].strip_prefix(']').filter(|_| n > 0).map(|rest| (&after[..n], rest))
}

fn meld_epoch_where(text: &str, pred: impl Fn(&str) -> bool) -> Option<i64> {
    text.match_indices("[MELD e:").find_map(|(i, _)| {
        let (digits, rest) = split_meld_tag(&text[i..])?;
        pred(rest).then(|| digits.parse().ok()).flatten()
    })
}

fn seal_tail(rest: &str) -> bool {
    rest.strip_prefix(" DIAGNOSIS SEALED: ").is_some_and(|s| {
        let n = s.bytes().take_while(|b| is_seat_byte(*b)).count();
        n > 0 && s.as_bytes().get(n) == Some(&b' ')
    })
}

/// `is_sealed(text, epoch)`.
pub fn is_sealed(text: &str, epoch: i64) -> bool { meld_epoch_where(text, seal_tail) == Some(epoch) }

/// Is this row itself the door's seal ([`sealed_row`])? Its [HOLD] keeps the floor until the REVEAL: it is the seat's take,
/// not a seat saying HOLD. Read from the row's start, so a seat quoting one in its own HOLD still holds.
pub fn opens_sealed(text: &str) -> bool { split_meld_tag(text).is_some_and(|(_, rest)| seal_tail(rest)) }

/// `is_reveal(text, epoch)`.
pub fn is_reveal(text: &str, epoch: i64) -> bool {
    meld_epoch_where(text, |rest| rest.strip_prefix(" REVEAL")
        .is_some_and(|t| t.as_bytes().first().is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_'))) == Some(epoch)
}

/// `required_parties(convener, invited)`.
pub fn required_parties(convener: Option<&str>, invited: &[String]) -> Vec<String> {
    match (convener.filter(|c| !c.is_empty()), invited) {
        (Some(c), [only]) if c.to_lowercase() != only.to_lowercase() => vec![c.to_string(), only.clone()],
        _ => invited.to_vec(),
    }
}

/// One row as `state` reads it — the caller maps the parsed row.
#[derive(Clone, Debug)]
pub struct ConvergeRow {
    /// `row.get("foreign") is not None` — JSON null reads as absent.
    pub foreign: bool, pub from: String, pub text: String, pub meld_marker: Option<String>,
}

/// `state(rows, epoch, parties)` -> `{sealed: [seat, in order], revealed}`.
pub fn state(rows: &[ConvergeRow], epoch: i64, parties: &[String]) -> (Vec<String>, bool) {
    let low: BTreeSet<String> = parties.iter().filter(|p| !p.is_empty()).map(|p| p.to_lowercase()).collect();
    let (mut sealed, mut seen_low, mut revealed) = (Vec::new(), BTreeSet::new(), false);
    for row in rows {
        if row.foreign || row.from.is_empty() { continue; }
        let frm_low = row.from.to_lowercase();
        if is_reveal(&row.text, epoch) && (low.contains(&frm_low) || row.from == SENDER) {
            revealed = true;
        } else if is_sealed(&row.text, epoch) && row.meld_marker.as_deref() == Some("HOLD")
            && low.contains(&frm_low) && seen_low.insert(frm_low)
        {
            sealed.push(row.from.clone());
        }
    }
    (sealed, revealed)
}

#[derive(Clone, Debug)]
pub struct Participant { pub seat: String, pub family: String, pub model: String }

/// `converge.participants(seed)` — the immutable participant snapshot declared at invite.
pub fn participants(seed: &str) -> Vec<Participant> {
    let Some(json_slice) = seed.rsplit_once("| participants=")
        .and_then(|(_, rest)| rest.rsplit_once("[HOLD]")).map(|(s, _)| s.trim())
        .filter(|s| s.starts_with('[') && !s.contains('\n')) else { return Vec::new() };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(json_slice) else { return Vec::new() };
    let text = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
    items.iter().filter_map(Value::as_object)
        .filter_map(|m| Some(Participant { seat: text(m, "seat")?, family: text(m, "family")?, model: text(m, "model")? }))
        .collect()
}

fn strip_contest_wrapper(text: &str) -> String {
    // Strip leading `(@seat )* [MELD e:N] `
    let mut s = text;
    while let Some(rest) = s.strip_prefix('@') {
        let tok = rest.bytes().take_while(|b| is_seat_byte(*b)).count();
        let ws = rest[tok..].bytes().take_while(u8::is_ascii_whitespace).count();
        if tok == 0 || ws == 0 { break; }
        s = &rest[tok + ws..];
    }
    if let Some((_, tail)) = split_meld_tag(s) {
        let ws = tail.bytes().take_while(u8::is_ascii_whitespace).count();
        if ws > 0 { s = &tail[ws..]; }
    }
    // Strip trailing ` [(YIELD|HOLD|DONE|ABORT|DIAGNOSIS)]`
    let trimmed = s.trim_end();
    for mk in ["[YIELD]", "[HOLD]", "[DONE]", "[ABORT]", "[DIAGNOSIS]"] {
        if let Some(prefix) = trimmed.strip_suffix(mk).filter(|p| p.ends_with(char::is_whitespace)) {
            return format!("{}\n", prefix.trim_end());
        }
    }
    s.to_string()
}

fn contest_payloads(stripped: &str) -> impl Iterator<Item = &str> {
    stripped.split('\n').filter_map(|line| line.strip_prefix("CONTEST: ").filter(|p| !p.is_empty()))
}

fn valid_witness_word(s: &str) -> bool {
    !s.is_empty() && s.len() <= 80 && s.bytes().all(|b| is_seat_byte(b) || matches!(b, b':' | b'/' | b'+'))
}

fn is_hex40(s: &str) -> bool { s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

fn parse_contest_line(payload: &str) -> Option<Map<String, Value>> {
    let Value::Object(mut map) = serde_json::from_str::<Value>(payload).ok()? else { return None };
    let mut witness = Map::new();
    for k in ["family", "model"] {
        if let Some(v) = map.remove(k) {
            if !v.as_str().is_some_and(valid_witness_word) { return None; }
            witness.insert(k.to_string(), v);
        }
    }
    let round_ok = map.get("round").and_then(Value::as_i64).is_some_and(|n| (1..=9999).contains(&n));
    let tip_ok = map.get("tip").and_then(Value::as_str).is_some_and(is_hex40);
    let req_keys: &[&str] = match map.get("kind").and_then(Value::as_str)? {
        "best" | "built" => &["seat"],
        "finding" => &["id", "text"],
        "review" => &["text"],
        _ => return None,
    };
    let fields_ok = round_ok && tip_ok && map.len() == 3 + req_keys.len() && req_keys.iter().all(|k| {
        map.get(*k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty() && !s.contains('\n') && s.len() <= 1200)
    });
    if !fields_ok { return None; }
    map.extend(witness);
    Some(map)
}

/// `converge.contest_lines(text)` -> `Ok(facts)` or `Err(why)`.
pub fn contest_lines(text: &str) -> Result<Vec<Map<String, Value>>, String> {
    const ERR: &str = "each CONTEST: line is one JSON object with round (1..9999), a full 40-hex tip, kind best|built|finding|review, seat for best/built, id+text for finding, text for review";
    let stripped = strip_contest_wrapper(text);
    contest_payloads(&stripped).map(|p| parse_contest_line(p).ok_or_else(|| ERR.to_string())).collect()
}

/// `contest_lines`'s claims as Python holds each one (`dict(value, **witnessed)`): the line's own key order, its launch labels
/// moved to the end (family, then model). None where `contest_lines` refuses. Read where the order is shown (`contests --json`).
pub fn contest_docs(text: &str) -> Option<Vec<fleetd_infra::pyjson::PyJson>> {
    use fleetd_infra::pyjson::{self, PyJson};
    contest_lines(text).ok()?;
    let stripped = strip_contest_wrapper(text);
    contest_payloads(&stripped).map(|payload| {
        let PyJson::Object(mut pairs) = pyjson::loads(payload)? else { return None };
        let mut labels = Vec::new();
        for key in ["family", "model"] {
            if let Some(at) = pairs.iter().position(|(k, _)| k == key) {
                let pair = pairs.remove(at);
                if pair.1.as_str().is_some_and(|s| !s.is_empty()) { labels.push(pair); }
            }
        }
        pairs.extend(labels);
        Some(PyJson::Object(pairs))
    }).collect()
}

/// `converge.blind_room(room, epoch, seat)`.
pub fn blind_room(room: &str, epoch: i128, seat: &str) -> String {
    let hex = fleetd_infra::crypto::sha256_hex(format!("{room}\0{epoch}\0{}", seat.to_lowercase()).as_bytes());
    format!("meld-blind-{epoch}-{}", &hex[..12])
}

/// `converge.diagnosis_row(epoch, seat, text)`.
pub fn diagnosis_row(epoch: i128, seat: &str, text: &str) -> String { format!("[MELD e:{epoch}] DIAGNOSIS {seat}: {text}") }

/// `converge.sealed_row(epoch, seat, n, of)`.
pub fn sealed_row(epoch: i128, seat: &str, n: usize, of: usize) -> String {
    format!("[MELD e:{epoch}] DIAGNOSIS SEALED: {seat} is in ({n} of {of} invited); every diagnosis shows together at the REVEAL [HOLD]")
}
