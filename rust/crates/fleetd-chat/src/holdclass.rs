
use crate::address::{py_word, scan_while};
use crate::meld::block::py_trim;
use crate::tags::starts_lit;
use fleetd_infra::shell::is_py_space;
use serde_json::{json, Map, Value};

pub const SILENT: &str = "SILENT";
pub const IRREVERSIBLE: &str = "IRREVERSIBLE";
pub const STOP: &str = "STOP";
pub const REDNESS: &str = "REDNESS";
pub const FOLLOW_UP: &str = "FOLLOW-UP";
pub const UNCLASSIFIED: &str = "UNCLASSIFIED";
pub const CANONICAL_CLASSES: [&str; 4] = [SILENT, IRREVERSIBLE, REDNESS, FOLLOW_UP];

/// `_ALIASES`: a class word, lowercased, to its canonical name.
fn alias(raw: &str) -> Option<&'static str> {
    match raw.to_lowercase().as_str() {
        "silent" => Some(SILENT),
        "irreversible" => Some(IRREVERSIBLE),
        "stop" => Some(STOP),
        "redness" => Some(REDNESS),
        "follow-up" | "follow_up" | "followup" => Some(FOLLOW_UP),
        _ => None,
    }
}

/// `normalize_class`: the canonical class, None for an empty one, or the refusal of an unknown one.
pub fn normalize_class(value: Option<&str>) -> Result<Option<&'static str>, String> {
    let Some(raw) = value.map(py_trim).filter(|v| !v.is_empty()) else { return Ok(None); };
    alias(raw).map(Some).ok_or_else(|| {
        let want = CANONICAL_CLASSES.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>().join("|");
        format!("unknown hold class {}; expected one of {want}", crate::render::py_repr(&Value::String(raw.to_string())))
    })
}

fn class_char(c: char) -> bool { c.is_ascii_alphabetic() || c == '_' || c == '-' }
/// A regex `\b` between chars[i-1] and chars[i].
fn boundary(cs: &[char], i: usize) -> bool { (i > 0 && py_word(cs[i - 1])) != (i < cs.len() && py_word(cs[i])) }
fn skip_space(cs: &[char], i: usize) -> usize { scan_while(cs, i, is_py_space) }
fn digit(c: char) -> bool { c.is_ascii_digit() || (!c.is_ascii() && c.is_numeric()) }
fn hexish(c: char) -> bool { c.is_ascii_digit() || matches!(c.to_ascii_lowercase(), 'a'..='f') }

/// Case-insensitive ASCII prefix of cs[i..].
fn starts_ci(cs: &[char], i: usize, lit: &str) -> bool {
    let n = lit.chars().count();
    i + n <= cs.len() && cs[i..i + n].iter().zip(lit.chars()).all(|(a, b)| a.eq_ignore_ascii_case(&b))
}

fn rskip_space(cs: &[char], mut i: usize) -> usize {
    while i > 0 && is_py_space(cs[i - 1]) { i -= 1; }
    i
}

/// `\b(?:hold[-_]?class|class)\s*[:=]\s*([a-zA-Z_-]+)\b` (IGNORECASE) at i: (the class word, the match end).
fn named_at(cs: &[char], i: usize) -> Option<(String, usize)> {
    if !boundary(cs, i) { return None; }
    let j = ["hold-class", "hold_class", "holdclass", "class"]
        .into_iter().find(|&lit| starts_ci(cs, i, lit)).map(|lit| skip_space(cs, i + lit.len()))?;
    if !matches!(cs.get(j), Some(':' | '=')) { return None; }
    let start = skip_space(cs, j + 1);
    let mut end = scan_while(cs, start, class_char);
    while end > start && !boundary(cs, end) { end -= 1; }
    (end > start).then(|| (cs[start..end].iter().collect(), end))
}

/// `\b(?:HOLD|STOP)\s*<open>\s*([a-zA-Z_-]+)\s*<close>` (IGNORECASE) at i.
fn bracketed_at(cs: &[char], i: usize, open: char, close: char) -> Option<(String, usize)> {
    if !boundary(cs, i) || !(starts_ci(cs, i, "hold") || starts_ci(cs, i, "stop")) { return None; }
    let j = skip_space(cs, i + 4);
    if cs.get(j) != Some(&open) { return None; }
    let start = skip_space(cs, j + 1);
    let end = scan_while(cs, start, class_char);
    let k = skip_space(cs, end);
    (end > start && cs.get(k) == Some(&close)).then(|| (cs[start..end].iter().collect(), k + 1))
}

/// `parse_hold_class`: the first explicit class an inline HOLD/STOP names, each pattern in turn, or None.
pub fn parse_hold_class(text: &str) -> Option<&'static str> {
    let cs: Vec<char> = text.chars().collect();
    type At = fn(&[char], usize) -> Option<(String, usize)>;
    for at in [named_at as At, |cs, i| bracketed_at(cs, i, '(', ')'), |cs, i| bracketed_at(cs, i, '[', ']')] {
        let mut i = 0;
        while i <= cs.len() {
            match at(&cs, i) {
                Some((got, end)) => {
                    if let Some(c) = alias(py_trim(&got)) { return Some(c); }
                    i = end.max(i + 1);
                }
                None => i += 1,
            }
        }
    }
    None
}

/// `is_blocking`: true unless the class is explicitly REDNESS or FOLLOW-UP.
pub fn is_blocking(hold_class: Option<&str>) -> bool {
    !matches!(hold_class.and_then(|c| alias(py_trim(c))), Some(REDNESS | FOLLOW_UP))
}

/// One classified hold (`classify_hold`).
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    pub hold_class: String, pub explicit: bool, pub blocking: bool,
    pub text: String, pub seat: Option<String>, at: Option<i64>,
}

impl Hold {
    pub fn json(&self) -> Value {
        let mut v = json!({
            "hold_class": self.hold_class, "explicit": self.explicit, "blocking": self.blocking,
            "disposition": if self.blocking { "block" } else { "follow-up" }, "text": self.text,
        });
        if let Some(seat) = &self.seat { v["seat"] = json!(seat); }
        v
    }
}

pub fn classify_hold(text: &str, hold_class: Option<&str>, seat: Option<&str>) -> Hold {
    let explicit = hold_class.map(py_trim).filter(|c| !c.is_empty()).map_or_else(|| parse_hold_class(text), alias);
    Hold {
        hold_class: explicit.unwrap_or(UNCLASSIFIED).to_string(),
        explicit: explicit.is_some(),
        blocking: is_blocking(explicit),
        text: py_trim(text).to_string(),
        seat: seat.filter(|s| !s.is_empty()).map(str::to_string),
        at: None,
    }
}

/// `evaluate_holds`: blocked when any hold blocks; the follow-ups never do.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HoldVerdict { pub blocking: Vec<Hold>, pub follow_ups: Vec<Hold>, pub why: String }

impl HoldVerdict {
    pub fn blocked(&self) -> bool { !self.blocking.is_empty() }
}

pub fn evaluate_holds(holds: &[Hold]) -> HoldVerdict {
    let (blocking, follow_ups): (Vec<Hold>, Vec<Hold>) = holds.iter().cloned().partition(|h| h.blocking);
    let why = blocking.iter().map(|h| {
        let from = h.seat.as_ref().map(|s| format!(" from {s}")).unwrap_or_default();
        let text = if h.text.is_empty() { "no reason given" } else { &h.text };
        format!("blocking hold ({}){from}: {text}", h.hold_class)
    }).collect::<Vec<_>>().join("; ");
    HoldVerdict { blocking, follow_ups, why }
}

/// `format_hold_text`: `HOLD class=<cls>: ` stamped onto a text that does not already declare that class.
pub fn format_hold_text(text: &str, hold_class: &str) -> Result<String, String> {
    let Some(canonical) = normalize_class(Some(hold_class))? else { return Ok(text.to_string()); };
    let body = py_trim(text);
    if parse_hold_class(body) == Some(canonical) { return Ok(body.to_string()); }
    Ok(format!("HOLD class={}: {body}", canonical.to_lowercase()))
}

fn mention_run(cs: &[char], mut i: usize) -> usize {
    // (?:@[\w.-]+\s+)*
    while cs.get(i) == Some(&'@') {
        let j = scan_while(cs, i + 1, |c| py_word(c) || matches!(c, '.' | '-'));
        let k = skip_space(cs, j);
        if j == i + 1 || k == j { break; }
        i = k;
    }
    i
}

/// `\[MELD e:\d+\]` at i: its end.
fn meld_tag(cs: &[char], i: usize) -> Option<usize> {
    if !starts_lit(cs, i, "[MELD e:") { return None; }
    let j = scan_while(cs, i + 8, digit);
    (j > i + 8 && cs.get(j) == Some(&']')).then_some(j + 1)
}

/// `_LEAD_STRIP`: the @mentions and the [MELD e:N] or [STANDING] tag a row opens with.
fn lead_strip(cs: &[char]) -> usize {
    let i = mention_run(cs, 0);
    let tag = meld_tag(cs, i).or_else(|| starts_lit(cs, i, "[STANDING]").then_some(i + 10));
    tag.map(|j| (j, skip_space(cs, j))).filter(|(j, k)| k > j).map_or(i, |(_, k)| k)
}

/// `_TAIL_MARKER`: (where the trailing `[MARKER]` and the whitespace around it start, the marker).
fn tail_marker(cs: &[char]) -> Option<(usize, &'static str)> {
    let end = rskip_space(cs, cs.len());
    [("[YIELD]", "YIELD"), ("[HOLD]", "HOLD"), ("[DONE]", "DONE"), ("[ABORT]", "ABORT")]
        .into_iter()
        .find(|(tag, _)| end >= tag.len() && starts_lit(cs, end - tag.len(), tag))
        .map(|(tag, m)| (rskip_space(cs, end - tag.len()), m))
}

/// `_SEED_ROW` / `_SEALED_ROW`: a row opening (past its @mentions) with [MELD e:N] and then `head` and one whitespace.
fn opens_with(cs: &[char], head: &str) -> bool {
    let Some(j) = meld_tag(cs, mention_run(cs, 0)) else { return false };
    let k = skip_space(cs, j);
    k > j && starts_lit(cs, k, head) && cs.get(k + head.chars().count()).is_some_and(|&c| is_py_space(c))
}

/// `_ADVICE_STOP`: `\bADVICE:\s*STOP\b` (IGNORECASE).
fn advice_stop(cs: &[char]) -> bool {
    (0..cs.len()).any(|i| {
        boundary(cs, i) && starts_ci(cs, i, "advice:") && {
            let j = skip_space(cs, i + 7);
            starts_ci(cs, j, "stop") && boundary(cs, j + 4)
        }
    })
}

/// `_REVIEW_HOLD_LEAD`: `\AHOLD(?:\s*[:(\[]|\s+class\s*[:=])` (IGNORECASE).
fn review_hold_lead(cs: &[char]) -> bool {
    if !starts_ci(cs, 0, "hold") { return false; }
    let j = skip_space(cs, 4);
    matches!(cs.get(j), Some(':' | '(' | '['))
        || (j > 4 && starts_ci(cs, j, "class") && matches!(cs.get(skip_space(cs, j + 5)), Some(':' | '=')))
}

/// `_AGREED_LINE` (IGNORECASE): a MELD OUTCOME: AGREED, or AGREED on a 40/64-hex commit, design or project/N.
fn agreed_line(cs: &[char]) -> bool {
    let after_agreed = |j: usize| -> bool {
        let k = skip_space(cs, j);
        if k == j { return false; }
        let hex = scan_while(cs, k, hexish) - k;
        if [40usize, 64].into_iter().any(|n| hex >= n && boundary(cs, k + n)) || (starts_ci(cs, k, "design") && boundary(cs, k + 6)) {
            return true;
        }
        if cs.get(k).is_some_and(char::is_ascii_alphanumeric) {
            let e = scan_while(cs, k + 1, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if e - k <= 64 && cs.get(e) == Some(&'/') && matches!(cs.get(e + 1), Some('1'..='9')) {
                return boundary(cs, scan_while(cs, e + 2, |c| c.is_ascii_digit()));
            }
        }
        false
    };
    (0..cs.len()).any(|i| boundary(cs, i) && (
        (starts_ci(cs, i, "meld outcome:") && {
            let j = skip_space(cs, i + 13);
            starts_ci(cs, j, "agreed") && boundary(cs, j + 6)
        }) || (starts_ci(cs, i, "agreed") && after_agreed(i + 6))
    ))
}

/// `_row_epoch_s`: a row's ts as unix seconds.
fn row_epoch(row: &Map<String, Value>) -> Option<i64> {
    match row.get("ts")? {
        Value::Number(n) => n.as_f64().map(|f| f as i64),
        Value::String(s) => fleetd_infra::time::UtcTimestamp::parse_iso_utc(s.get(..19)?).map(|t| t.as_unix_f64() as i64),
        _ => None,
    }
}

/// One AGREED block fleetd heard, as `extract_room_holds` reads it: (seat, unix seconds it was heard).
pub struct HeardAgreed { pub seat: String, pub at: Option<i64> }

#[derive(Clone, Debug, Default)]
pub struct RoomHoldsState {
    blocking: Vec<(String, Hold)>,
    follow_ups: Vec<Hold>,
}

impl RoomHoldsState {
    /// Fold one room row in order, resetting on a new `PROBLEM:` seed.
    pub fn feed_row(&mut self, row: &Map<String, Value>) {
        let text = row.get("text").map(crate::render::py_str).unwrap_or_default();
        if text.is_empty() {
            return;
        }
        let cs: Vec<char> = text.chars().collect();
        if opens_with(&cs, "PROBLEM:") {
            self.blocking.clear();
            self.follow_ups.clear();
            return;
        }
        if opens_with(&cs, "DIAGNOSIS SEALED:") {
            return;
        }
        let frm_raw = row.get("from").or_else(|| row.get("seat")).map(crate::render::py_str).unwrap_or_default();
        let frm = py_trim(&frm_raw);
        let frm_cf = frm.to_lowercase();
        let marker = row.get("meld_marker").and_then(Value::as_str).filter(|m| !m.is_empty())
            .or_else(|| tail_marker(&cs).map(|t| t.1));
        let stripped = &cs[lead_strip(&cs)..];
        let body_raw: String = stripped[..tail_marker(stripped).map_or(stripped.len(), |(at, _)| at)].iter().collect();
        let body = py_trim(&body_raw);
        let bc: Vec<char> = body.chars().collect();
        let explicit = parse_hold_class(body);
        if advice_stop(&bc) || (marker == Some("HOLD") && (explicit.is_some() || review_hold_lead(&bc))) {
            let mut rec = classify_hold(body, explicit, Some(frm));
            rec.at = row_epoch(row);
            if rec.blocking {
                let key = if frm_cf.is_empty() { format!("row:{}", self.blocking.len()) } else { frm_cf };
                match self.blocking.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = rec,
                    None => self.blocking.push((key, rec)),
                }
            } else {
                self.follow_ups.push(rec);
            }
        } else if marker == Some("DONE") && agreed_line(&bc) && !frm_cf.is_empty() {
            self.blocking.retain(|(k, _)| *k != frm_cf);
        }
    }

    /// Apply heard AGREED blocks (clearing any seat's blocking hold older than its heard AGREED) and return active holds.
    pub fn finish(&self, heard: &[HeardAgreed]) -> Vec<Hold> {
        let mut blocking = self.blocking.clone();
        for h in heard {
            let seat = py_trim(&h.seat).to_lowercase();
            if let Some(pos) = blocking.iter().position(|(k, _)| *k == seat)
                .filter(|&p| blocking[p].1.at.zip(h.at).is_some_and(|(hold_at, at)| at > hold_at))
            {
                blocking.remove(pos);
            }
        }
        blocking.into_iter().map(|(_, h)| h).chain(self.follow_ups.iter().cloned()).collect()
    }

    /// Approximate heap bytes occupied by this folded hold state.
    pub fn approx_bytes(&self) -> usize {
        let hold_bytes = |h: &Hold| {
            std::mem::size_of::<Hold>()
                + h.hold_class.capacity()
                + h.text.capacity()
                + h.seat.as_ref().map_or(0, String::capacity)
        };
        let b: usize = self.blocking.iter().map(|(k, h)| k.capacity() + hold_bytes(h)).sum();
        let f: usize = self.follow_ups.iter().map(hold_bytes).sum();
        std::mem::size_of::<Self>() + b + f
    }
}

/// `extract_room_holds`: the review and STOP holds of a meld room's rows since its newest seed. An ADVICE: STOP and a review
/// [HOLD] (an explicit class, or a body opening HOLD:) count; a turn's HOLDING, a seed and a sealed diagnosis do not. A later
/// DONE that agrees clears that seat's blocking hold, as does an AGREED block fleetd heard after it; a follow-up stays.
#[cfg(test)]
fn extract_room_holds(rows: &[Map<String, Value>], heard: &[HeardAgreed]) -> Vec<Hold> {
    let mut state = RoomHoldsState::default();
    for row in rows {
        state.feed_row(row);
    }
    state.finish(heard)
}

/// Holds by class, for a summary line.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_parse_and_format_hold_labels() {
        assert_eq!(parse_hold_class("HOLD class=silent: the gate never ran"), Some(SILENT));
        assert_eq!(parse_hold_class("hold-class: follow-up"), Some(FOLLOW_UP));
        assert_eq!(parse_hold_class("STOP (irreversible) drops a table"), Some(IRREVERSIBLE));
        assert_eq!(parse_hold_class("HOLD [ redness ]"), Some(REDNESS));
        assert_eq!(parse_hold_class("subclass=silent"), None);
        assert_eq!(parse_hold_class("class=bogus then class=silent"), Some(SILENT));
        assert_eq!(parse_hold_class("class=silent-"), Some(SILENT));
        assert_eq!(normalize_class(Some("  ")), Ok(None));
        assert!(normalize_class(Some("loud")).unwrap_err().contains("expected one of silent|irreversible|redness|follow-up"));
        assert_eq!(format_hold_text("the gate never ran", "silent").unwrap(), "HOLD class=silent: the gate never ran");
        assert_eq!(format_hold_text("HOLD (silent): x", "silent").unwrap(), "HOLD (silent): x");
    }

    #[test]
    fn a_room_holds_until_the_holder_agrees() {
        let row = |from: &str, text: &str, marker: Option<&str>| {
            let mut m = Map::new();
            m.insert("from".into(), json!(from));
            m.insert("text".into(), json!(text));
            if let Some(mk) = marker {
                m.insert("meld_marker".into(), json!(mk));
            }
            m
        };
        let rows = vec![
            row("a", "@b [MELD e:5] PROBLEM: review x [HOLD]", None),
            row("b", "@a [MELD e:5] HOLDING: reading [HOLD]", Some("HOLD")),
            row("b", "@a [MELD e:5] HOLD: class=silent the test never ran [HOLD]", Some("HOLD")),
            row("c", "@a [MELD e:5] HOLD class=follow-up: rename later [HOLD]", Some("HOLD")),
        ];
        let got = extract_room_holds(&rows, &[]);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].blocking && got[0].hold_class == SILENT && got[0].seat.as_deref() == Some("b"));
        assert!(!got[1].blocking && got[1].hold_class == FOLLOW_UP);
        let mut more = rows.clone();
        more.push(row("b", "@a [MELD e:5] MELD OUTCOME: AGREED | BAR: x [DONE]", Some("DONE")));
        assert_eq!(extract_room_holds(&more, &[]).len(), 1);
        assert!(evaluate_holds(&got).why.starts_with("blocking hold (SILENT) from b: HOLD: class=silent the test never ran"));
    }
}
