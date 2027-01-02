
use super::block::{self as meldblock, Outcome};
use crate::agreement::{self, JudgeRow, RoomRecord};
use crate::render::Row;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const STYLE: &str = "meeting.style";
/// Minutes with no row from anyone after which a meeting is stalled: the default a meeting with no stamped norm reads.
pub const STALL_M: i64 = 30;
/// Hours of inactivity after which a meeting is abandoned.
pub const ABANDON_AFTER_H: i64 = 24;
/// Whether the meeting quote rule is enabled by default.
pub const QUOTE_RULE: bool = true;
/// `QUOTE_FLOOR`: the shortest quote the quote rule reads as a line of the change.
pub const QUOTE_FLOOR: usize = 8;
/// `ADVICE`: the advisor's three answers, closed.
pub const ADVICE: [&str; 3] = ["plan", "correction", "stop"];
pub const WAKE_SENDER: &str = "meetings";
const SUBMIT: &str = "MELD SUBMIT";

/// The team's norms as `read_norms` returns them: stamped groups plus the
/// `fallback` keys (`style`, `stall_m`, `abandon_h`, `quote`) it inherits.
#[derive(Clone, Debug, Default)]
pub struct Norms {
    pub style: Option<String>,
    pub stall_m: Option<i64>,
    pub abandon_h: Option<i64>,
    pub quote: Option<bool>,
    pub tip: Option<String>,
    pub ask: Option<String>,
    pub converge: Option<bool>,
    pub blind: Option<i64>,
    /// ` kind=<word>` — the meld kind the seed was stamped with (`coordinate`
    /// today); None for the converge/pair/row rooms that carry no kind mark.
    pub kind: Option<String>,
}

impl Norms {
    /// `n["style"]` / `n["stall_m"]` / `n["abandon_h"]` / `n.get("ask")` — the
    /// keys lifecycle reads. Missing groups stay None (Python KeyError is
    /// unreachable: every caller's norms come from `read_norms`, which always
    /// sets style/stall_m/abandon_h/quote).
    pub fn style(&self) -> &str {
        self.style.as_deref().unwrap_or("")
    }
    pub fn stall_m(&self) -> i64 {
        self.stall_m.unwrap_or(STALL_M)
    }
    pub fn abandon_h(&self) -> i64 {
        self.abandon_h.unwrap_or(0)
    }
    pub fn ask(&self) -> Option<&str> {
        self.ask.as_deref()
    }
}

/// `meeting.stamp(n, tip=None, ask=None, converge=False, blind=None)`.
pub fn stamp(
    n: &Norms,
    tip: Option<&str>,
    ask: Option<&str>,
    converge: bool,
    blind: Option<i64>,
) -> String {
    let mark = match (converge, blind) {
        (true, Some(w)) if w > 0 => format!(" converge=blind:{}s", w),
        (true, _) => " converge=on".to_string(),
        _ => String::new(),
    };
    let ask_s = match ask {
        Some(a) if !a.is_empty() => format!(" ask={}", a),
        _ => String::new(),
    };
    let tip_s = match tip {
        Some(t) if !t.is_empty() => format!(" tip={}", t),
        _ => String::new(),
    };
    let kind_s = match n.kind.as_deref() {
        Some(k) if !k.is_empty() => format!(" kind={}", k),
        _ => String::new(),
    };
    let quote_s = if n.quote.unwrap_or(false) { "on" } else { "off" };
    format!(
        "NORMS: style={} stall={}m abandon={}h quote={}{}{}{}{}",
        n.style(),
        n.stall_m(),
        n.abandon_h(),
        quote_s,
        ask_s,
        tip_s,
        mark,
        kind_s
    )
}

/// One `_NORMS.search(seed)` match: groups 1-7, verbatim.
#[derive(Clone, Debug, Default)]
pub struct NormsMatch {
    pub style: String,
    pub stall: String,
    pub abandon: String,
    pub quote: String,
    pub ask: Option<String>,
    pub tip: Option<String>,
    pub converge: Option<String>,
    pub kind: Option<String>,
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `_ADVICE.search(text).group(1)` — `\bADVICE: (PLAN|CORRECTION|STOP)\b`.
pub fn advice_kind(text: &str) -> Option<&'static str> {
    let b = text.as_bytes();
    for (i, _) in text.match_indices("ADVICE:") {
        if i > 0 && is_word_byte(b[i - 1]) {
            continue;
        }
        let mut j = i + "ADVICE:".len();
        if j < b.len() && b[j] == b' ' {
            j += 1;
            for w in ["PLAN", "CORRECTION", "STOP"] {
                if text[j..].starts_with(w) {
                    let end = j + w.len();
                    if end >= b.len() || !is_word_byte(b[end]) {
                        return Some(w);
                    }
                }
            }
        }
    }
    None
}

/// `_NORMS.search(seed)` — hand-matched (the pattern is fixed).
pub fn norms_search(seed: &str) -> Option<NormsMatch> {
    let b = seed.as_bytes();
    for (i, _) in seed.match_indices("NORMS:") {
        if i > 0 && is_word_byte(b[i - 1]) {
            continue;
        }
        let mut j = i + "NORMS:".len();
        // ` style=` is literal (the space is part of the pattern).
        if !seed[j..].starts_with(" style=") {
            continue;
        }
        j += " style=".len();
        let style = ["pair", "standup", "council"]
            .iter()
            .find(|s| seed[j..].starts_with(**s))
            .map(|s| s.to_string());
        let Some(style) = style else { continue };
        j += style.len();
        if !seed[j..].starts_with(" stall=") {
            continue;
        }
        j += " stall=".len();
        // \d{1,5}m — try run lengths 5..=1 until 'm' follows.
        let stall_end = match_digits_then(seed, j, 5, 'm');
        let Some(stall_end) = stall_end else { continue };
        let stall = seed[j..stall_end].to_string();
        j = stall_end + 1; // past 'm'
        if !seed[j..].starts_with(" abandon=") {
            continue;
        }
        j += " abandon=".len();
        let Some(abandon_end) = match_digits_then(seed, j, 4, 'h') else {
            continue;
        };
        let abandon = seed[j..abandon_end].to_string();
        j = abandon_end + 1;
        if !seed[j..].starts_with(" quote=") {
            continue;
        }
        j += " quote=".len();
        let quote = if seed[j..].starts_with("on") {
            j += 2;
            "on".to_string()
        } else if seed[j..].starts_with("off") {
            j += 3;
            "off".to_string()
        } else {
            continue;
        };
        // optional groups — each tried independently, no trailing anchor.
        let mut ask = None;
        let mut tip = None;
        let mut converge = None;
        let mut k = j;
        if seed[k..].starts_with(" ask=help") {
            ask = Some("help".to_string());
            k += " ask=help".len();
        }
        if seed[k..].starts_with(" tip=") {
            let t = k + " tip=".len();
            let tb = seed.as_bytes();
            // bytes first: a non-ASCII byte fails the class without slicing
            // mid-char; `[0-9a-f]{40}` has no trailing boundary.
            if t + 40 <= tb.len()
                && tb[t..t + 40]
                    .iter()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
            {
                tip = Some(seed[t..t + 40].to_string());
                k = t + 40;
            }
        }
        if seed[k..].starts_with(" converge=") {
            let c = k + " converge=".len();
            if seed[c..].starts_with("on") {
                converge = Some("on".to_string());
            } else if seed[c..].starts_with("blind:") {
                // blind:\d{1,6}s — digits then literal 's'
                let d = c + "blind:".len();
                let mut e = d;
                while e < seed.len() && e - d < 6 && seed.as_bytes()[e].is_ascii_digit() {
                    e += 1;
                }
                // backtrack: need at least 1 digit and 's' right after
                let mut ok = None;
                for end in (d + 1..=e).rev() {
                    if seed[end..].starts_with('s') {
                        ok = Some((d, end));
                        break;
                    }
                }
                if let Some((ds, de)) = ok {
                    let _ = ds;
                    converge = Some(format!("blind:{}s", &seed[d..de]));
                }
            }
        }
        let mut kind = None;
        if seed[k..].starts_with(" kind=") {
            let d = k + " kind=".len();
            let kb = seed.as_bytes();
            let mut e = d;
            while e < kb.len() && (kb[e].is_ascii_lowercase() || kb[e] == b'-') {
                e += 1;
            }
            if e > d {
                kind = Some(seed[d..e].to_string());
                k = e;
            }
        }
        let _ = k;
        return Some(NormsMatch {
            style,
            stall,
            abandon,
            quote,
            ask,
            tip,
            converge,
            kind,
        });
    }
    None
}

/// `\d{1,max}` then literal `lit`: longest run whose next byte is `lit`.
fn match_digits_then(seed: &str, j: usize, max: usize, lit: char) -> Option<usize> {
    let b = seed.as_bytes();
    let mut e = j;
    while e < b.len() && e - j < max && b[e].is_ascii_digit() {
        e += 1;
    }
    for end in (j + 1..=e).rev() {
        if seed[end..].starts_with(lit) {
            return Some(end);
        }
    }
    None
}

/// `read_norms(seed, fallback)`.
pub fn read_norms(seed: &str, fallback: &Norms) -> Norms {
    let Some(m) = norms_search(seed) else {
        let mut out = fallback.clone();
        out.tip = None;
        return out;
    };
    let mut got = Norms {
        style: Some(m.style),
        stall_m: m.stall.parse().ok(),
        abandon_h: m.abandon.parse().ok(),
        quote: Some(m.quote == "on"),
        tip: m.tip,
        kind: m.kind,
        ..Norms::default()
    };
    if let Some(ask) = m.ask {
        got.ask = Some(ask);
    }
    if let Some(converge) = m.converge {
        got.converge = Some(true);
        if let Some(rest) = converge.strip_prefix("blind:") {
            if let Some(num) = rest.strip_suffix('s') {
                // `converge and ... and int(...)` — a 0 is falsy and the key
                // is not written, same as `ask`/`tip`'s `if v` filter.
                if let Ok(v) = num.parse::<i64>() {
                    if v != 0 {
                        got.blind = Some(v);
                    }
                }
            }
        }
    }
    got
}

pub fn row_time(ts: Option<&str>) -> Option<i64> {
    fleetd_infra::time::strptime_head_epoch(ts?)
}

/// One lifecycle input row: `{from, text, at, marker, ready}` — `ready` rides
/// along unused (the lifecycle never reads it; `wakes_of`/`_rescuers` do).
#[derive(Clone, Debug)]
pub struct Spoken {
    pub from: String,
    pub text: String,
    pub at: Option<i64>,
    pub marker: Option<String>,
    pub ready: Option<i128>,
}

/// `lifecycle`'s answer: `{state, why, idle_m, owed}` (+ the STOP-advice
/// hold keys the fold never reads — omitted).
#[derive(Clone, Debug)]
pub struct Life {
    pub state: String,
    pub why: String,
    pub idle_m: i64,
    pub owed: Vec<String>,
}

/// `meeting._agreed`: (agreed, why when every side closed without it). A meld on a commit is decided by the agreement record
/// alone (`agreement::room_record`, the one the land is published from); `record` None is a record nobody could read.
fn agreed(spoken: &[Spoken], parties: &BTreeSet<String>, style: &str, record: Option<&RoomRecord>) -> (bool, String) {
    if style == "standup" {
        let done: BTreeSet<&str> = spoken
            .iter()
            .filter(|r| r.marker.as_deref() == Some("DONE"))
            .map(|r| r.from.as_str())
            .collect();
        return (!parties.is_empty() && parties.iter().all(|p| done.contains(p.as_str())), String::new());
    }
    let block_of = |r: &Spoken| {
        meldblock::parse_outcome(&r.text).0.map(|block| JudgeRow::new(r.from.clone(), block, None, r.text.contains(SUBMIT)))
    };
    let blocks: Vec<JudgeRow> = spoken.iter().filter_map(block_of).collect();
    if blocks.iter().any(|b| meldblock::code_tip(b.block.get("tip").map(|s| s.as_str())).is_some()) {
        let Some(record) = record else {
            return (false, "every side closed; fleetd's agreement record could not be read".into());
        };
        if record.outcome == "AGREED" {
            // Hearing precedes posting: only matching closes in this epoch seal the room, and a seat the record counts closes too.
            let signers: BTreeSet<&String> = parties.iter().chain(record.seats.iter()).collect();
            let closed: Vec<JudgeRow> = spoken
                .iter()
                .filter(|r| r.marker.as_deref() == Some("DONE") && signers.contains(&r.from))
                .filter_map(block_of)
                .collect();
            let need = if style == "council" { parties.len().max(2) } else { 2 };
            let posted = agreement::judge(&closed, need, &[]);
            if posted.outcome == "AGREED" && posted.tip == record.tip && posted.seats.iter().all(|s| record.seats.contains(s)) {
                return (true, String::new());
            }
            return (false, "every side closed without matching posted countersigns on the recorded tip".into());
        }
        return (false, format!("every side closed and the agreement record says {}: {}", record.outcome, record.why));
    }
    let need = if style == "council" { parties.len() } else { 2 };
    let verdict = agreement::judge(&blocks, need.max(2), &[]);
    (verdict.outcome == "AGREED", "every side closed with no agreement".into())
}

/// `meeting._last_blocks` — {seat: its last outcome block}.
fn last_blocks(spoken: &[Spoken]) -> BTreeMap<String, Outcome> {
    let mut out = BTreeMap::new();
    for r in spoken {
        if let Some(block) = meldblock::reported_outcome(&r.text) {
            out.insert(r.from.clone(), block);
        }
    }
    out
}

/// `meeting._tip_moved` — None when the agreed seats share one tip.
fn tip_moved(spoken: &[Spoken], blocks: &BTreeMap<String, Outcome>, agreed_seats: &[String]) -> Option<(String, Vec<String>)> {
    let tips: BTreeSet<&str> = agreed_seats
        .iter()
        .filter_map(|s| blocks.get(s))
        .filter_map(|b| b.get("tip").map(|s| s.as_str()))
        .collect();
    if tips.len() < 2 {
        return None;
    }
    // `next(...)` over reversed(spoken): the newest AGREED row carrying a
    // "MELD OUTCOME" head. A plain-form outcome has no head; Python's next()
    // would raise StopIteration — unreachable on fixture paths, treated as
    // no move here (documented edge).
    let newest = spoken
        .iter()
        .rev()
        .filter(|r| agreed_seats.iter().any(|s| s == &r.from) && r.text.to_uppercase().contains("MELD OUTCOME"))
        .find_map(|r| blocks.get(&r.from))
        .and_then(|b| b.get("tip").cloned())?;
    let stale: Vec<String> = agreed_seats
        .iter()
        .filter(|s| {
            blocks
                .get(*s)
                .and_then(|b| b.get("tip"))
                .map(|t| t != &newest)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    let mut stale_sorted = stale.clone();
    stale_sorted.sort();
    Some((
        format!(
            "the tip moved to {}: {} agreed on an older tip; waiting on {}",
            &newest[..newest.len().min(12)],
            stale_sorted.join(", "),
            stale_sorted.join(", ")
        ),
        stale_sorted,
    ))
}

/// The invited seats that answered their turn in this epoch: each whose last marked chunk is a YIELD posted after the
/// convener's last marked chunk (or its seed). A joiner's YIELD hands the floor to the convener and only the convener's
/// next chunk hands it out again, so a seat that yielded owes no move a stall wakes it for. `spoken` is one epoch's
/// rows, so a YIELD from an older epoch excuses nobody.
pub fn yielded(spoken: &[Spoken]) -> BTreeSet<String> {
    let convener = spoken.first().map(|r| r.from.as_str());
    let back = spoken.iter().rposition(|r| Some(r.from.as_str()) == convener && r.marker.is_some()).unwrap_or(0);
    let mut last: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    for (i, r) in spoken.iter().enumerate().filter(|(_, r)| Some(r.from.as_str()) != convener) {
        if let Some(mk) = r.marker.as_deref() {
            last.insert(r.from.as_str(), (i, mk));
        }
    }
    last.into_iter().filter(|(_, (i, mk))| *mk == "YIELD" && *i > back).map(|(s, _)| s.to_string()).collect()
}

/// `head` and "waiting on" the seats of `rest` that still owe: the ones that yielded stand aside, and the convener is
/// asked only when no invited seat still owes, since every YIELD hands it the floor; with the convener closed too, nobody
/// owes. -> (the words, the seats a stall wakes). `none` names the seats an empty `rest` waits on.
fn waiting(head: &str, rest: Vec<String>, none: &str, yielded: &BTreeSet<String>, convener: Option<&String>, done: &BTreeSet<String>) -> (String, Vec<String>) {
    let (stood, asked): (Vec<String>, Vec<String>) = rest.into_iter().partition(|s| yielded.contains(s));
    if stood.is_empty() {
        let on = if asked.is_empty() { none.to_string() } else { asked.join(", ") };
        return (format!("{head}waiting on {on}"), asked);
    }
    let head = format!("{head}{} yielded; ", stood.join(", "));
    let joiners: Vec<String> = asked.into_iter().filter(|s| Some(s) != convener).collect();
    if !joiners.is_empty() {
        return (format!("{head}waiting on {}", joiners.join(", ")), joiners);
    }
    match convener.filter(|c| !done.contains(*c)) {
        Some(c) => (format!("{head}waiting on {c}"), vec![c.clone()]),
        None => (format!("{head}nobody owes the move"), Vec::new()),
    }
}

/// `meeting._owed` — (whose move a stalled meeting waits on, those seats). A seat that `yielded` is never among them.
fn owed(spoken: &[Spoken], parties: &BTreeSet<String>, joined: &BTreeSet<String>, done: &BTreeSet<String>) -> (String, Vec<String>) {
    let convener = spoken.first().map(|r| r.from.clone()).filter(|c| parties.contains(c));
    let yielded = yielded(spoken);
    let closed: BTreeSet<String> = parties.intersection(done).cloned().collect();
    if !closed.is_empty() {
        let mut rest: Vec<String> = parties.difference(done).cloned().collect();
        rest.sort();
        let mut c: Vec<String> = closed.into_iter().collect();
        c.sort();
        return waiting(&format!("{} closed; ", c.join(", ")), rest, "", &yielded, convener.as_ref(), done);
    }
    let mut unjoined: Vec<String> = parties
        .difference(joined)
        .filter(|p| !done.contains(*p))
        .filter(|p| Some(*p) != convener.as_ref())
        .cloned()
        .collect();
    unjoined.sort();
    if joined.is_empty() {
        let why = if unjoined.is_empty() {
            "nobody joined".to_string()
        } else {
            format!("nobody joined: {}", unjoined.join(", "))
        };
        return (why, unjoined);
    }
    let blocks = last_blocks(spoken);
    let mut agreed_seats: Vec<String> = blocks
        .iter()
        .filter(|(_, b)| b.get("outcome").map(|o| o == "AGREED").unwrap_or(false))
        .map(|(s, _)| s.clone())
        .collect();
    agreed_seats.sort();
    if agreed_seats.len() > 1 {
        if let Some(moved) = tip_moved(spoken, &blocks, &agreed_seats) {
            return moved;
        }
    }
    if !agreed_seats.is_empty() {
        let agreed_set: BTreeSet<String> = agreed_seats.iter().cloned().collect();
        let mut rest: Vec<String> = parties.difference(&agreed_set).cloned().collect();
        rest.sort();
        return waiting(&format!("{} agreed; ", agreed_seats.join(", ")), rest, "a second seat", &yielded, convener.as_ref(), done);
    }
    let turns: Vec<&Spoken> = spoken
        .iter()
        .skip(1)
        .filter(|r| matches!(r.marker.as_deref(), Some("YIELD") | Some("HOLD")) && !super::converge::opens_sealed(&r.text))
        .collect();
    if let Some(last_turn) = turns.last() {
        if last_turn.marker.as_deref() == Some("HOLD") {
            return (
                format!("{} said HOLD and went quiet", last_turn.from),
                vec![last_turn.from.clone()],
            );
        }
        // A joiner's last YIELD stands it aside with the others that yielded; the convener's hands the floor round.
        if yielded.contains(&last_turn.from) {
            let mut rest: Vec<String> = parties.difference(done).cloned().collect();
            rest.sort();
            return waiting("", rest, "the others", &yielded, convener.as_ref(), done);
        }
        let mut rest: Vec<String> = parties
            .difference(&BTreeSet::from([last_turn.from.clone()]))
            .filter(|p| !done.contains(*p))
            .cloned()
            .collect();
        rest.sort();
        return waiting(&format!("{} yielded; ", last_turn.from), rest, "the others", &yielded, convener.as_ref(), done);
    }
    // Before a blind round's REVEAL a sealed seat has done all it can: only the seats not in yet owe a move.
    let sealed: BTreeSet<String> = spoken.iter().filter(|r| super::converge::opens_sealed(&r.text)).map(|r| r.from.clone()).collect();
    if !sealed.is_empty() && !spoken.iter().any(|r| r.text.lines().next().is_some_and(|l| l.contains("] REVEAL converge round "))) {
        let rest = parties.iter().filter(|p| !done.contains(*p) && !sealed.contains(*p)).cloned().collect();
        return (format!("{} posted a take; yours is not in", sealed.into_iter().collect::<Vec<_>>().join(", ")), rest);
    }
    let marked: BTreeSet<&str> = spoken
        .iter()
        .filter(|r| r.marker.is_some())
        .map(|r| r.from.as_str())
        .collect();
    let mut quiet: Vec<String> = joined
        .difference(done)
        .filter(|s| parties.contains(*s) && !marked.contains(s.as_str()))
        .cloned()
        .collect();
    quiet.sort();
    if !quiet.is_empty() {
        return (format!("{} joined and went quiet", quiet.join(", ")), quiet);
    }
    let mut rest: Vec<String> = parties.difference(done).cloned().collect();
    rest.sort();
    ("nobody has the floor".to_string(), rest)
}

/// `meeting.lifecycle(spoken, parties, now, n, record)`.
pub fn lifecycle(spoken: &[Spoken], parties: &[String], now: i64, n: &Norms, record: Option<&RoomRecord>) -> Life {
    // A machine sender opens meetings and can answer nothing: it is never a seat whose move it is.
    let parties: BTreeSet<String> = parties.iter().filter(|p| !p.is_empty() && !crate::store::is_machine(p)).cloned().collect();
    let last = spoken.iter().filter_map(|r| r.at).max();
    let idle_m = match last {
        Some(l) => (now - l).div_euclid(60),
        None => 0,
    };
    let convener = spoken.first().map(|r| r.from.clone());
    if n.ask() == Some("help") {
        let advice: Vec<&Spoken> = spoken
            .iter()
            .filter(|r| {
                parties.contains(&r.from)
                    && Some(&r.from) != convener.as_ref()
                    && advice_kind(&r.text).is_some()
            })
            .collect();
        if let Some(first) = advice.first() {
            let kind = advice_kind(&first.text).unwrap_or_default();
            // kind == "STOP" would classify the hold; the keys are unread.
            let _ = kind == "STOP";
            return Life {
                state: "agreed".into(),
                why: format!("answered {}", kind),
                idle_m,
                owed: vec![],
            };
        }
    }
    if n.kind.as_deref() == Some(super::coordinate::KIND) {
        return coordinate_life(spoken, &parties, idle_m, n);
    }
    let (is_agreed, unagreed) = agreed(spoken, &parties, n.style(), record);
    if is_agreed {
        return Life { state: "agreed".into(), why: String::new(), idle_m, owed: vec![] };
    }
    if spoken.iter().any(|r| r.marker.as_deref() == Some("ABORT") && parties.contains(&r.from)) {
        return Life { state: "abandoned".into(), why: "ended by an ABORT".into(), idle_m, owed: vec![] };
    }
    let done: BTreeSet<String> = spoken
        .iter()
        .filter(|r| r.marker.as_deref() == Some("DONE"))
        .map(|r| r.from.clone())
        .collect();
    if !parties.is_empty() && parties.iter().all(|p| done.contains(p)) {
        return Life {
            state: "abandoned".into(),
            why: if unagreed.is_empty() { "every side closed with no agreement".into() } else { unagreed },
            idle_m,
            owed: vec![],
        };
    }
    if n.converge == Some(true) && standing_reveal(spoken, &parties).is_some_and(|head| head.ends_with("): 0 diagnosis(es)")) {
        return Life {
            state: "abandoned".into(),
            why: "a silent converge round produced no diagnosis".into(),
            idle_m,
            owed: vec![],
        };
    }
    let held = || spoken.iter().skip(1).any(|r| r.marker.as_deref() == Some("HOLD") && parties.contains(&r.from) && !super::converge::opens_sealed(&r.text));
    if n.converge == Some(true) && parties.len() == 1 && standing_reveal(spoken, &parties).is_some() && !held() {
        return Life { state: "closed".into(), why: "one seat was invited and its round is revealed".into(), idle_m, owed: vec![] };
    }
    if let Some(why) = auto_closed(spoken, &parties) {
        return Life {
            state: "closed".into(),
            why,
            idle_m,
            owed: vec![],
        };
    }
    if idle_m >= n.abandon_h() * 60 {
        return Life {
            state: "abandoned".into(),
            why: format!("nobody moved for {}h", n.abandon_h()),
            idle_m,
            owed: vec![],
        };
    }
    let joined: BTreeSet<String> = spoken
        .iter()
        .filter(|r| Some(&r.from) != convener.as_ref())
        .map(|r| r.from.clone())
        .collect();
    if idle_m < n.stall_m() {
        return Life {
            state: if joined.is_empty() { "open".into() } else { "active".into() },
            why: String::new(),
            idle_m,
            owed: vec![],
        };
    }
    let (why, owed_seats) = owed(spoken, &parties, &joined, &done);
    Life { state: "stalled".into(), why, idle_m, owed: owed_seats }
}

/// `lifecycle` for a coordinate meld (` kind=coordinate` in the seed's NORMS): no agreement block is owed — the room
/// closes the moment every invited party has posted a plain DONE, an ABORT still abandons it, and a stalled room owes
/// only the parties that have not closed. YIELD and HOLD pass no floor here, so they excuse nobody: DONE is the only
/// answer the kind counts.
fn coordinate_life(spoken: &[Spoken], parties: &BTreeSet<String>, idle_m: i64, n: &Norms) -> Life {
    if spoken.iter().any(|r| r.marker.as_deref() == Some("ABORT") && parties.contains(&r.from)) {
        return Life { state: "abandoned".into(), why: "ended by an ABORT".into(), idle_m, owed: vec![] };
    }
    let done: BTreeSet<String> = spoken
        .iter()
        .filter(|r| r.marker.as_deref() == Some("DONE"))
        .map(|r| r.from.clone())
        .collect();
    if !parties.is_empty() && parties.iter().all(|p| done.contains(p)) {
        return Life { state: "closed".into(), why: String::new(), idle_m, owed: vec![] };
    }
    if idle_m >= n.abandon_h() * 60 {
        return Life {
            state: "abandoned".into(),
            why: format!("nobody moved for {}h", n.abandon_h()),
            idle_m,
            owed: vec![],
        };
    }
    let convener = spoken.first().map(|r| r.from.clone());
    let joined: BTreeSet<String> = spoken
        .iter()
        .filter(|r| Some(&r.from) != convener.as_ref())
        .map(|r| r.from.clone())
        .collect();
    if idle_m < n.stall_m() {
        return Life {
            state: if joined.is_empty() { "open".into() } else { "active".into() },
            why: String::new(),
            idle_m,
            owed: vec![],
        };
    }
    let mut owed_seats: Vec<String> = parties.difference(&done).cloned().collect();
    owed_seats.sort();
    let mut closed: Vec<String> = parties.intersection(&done).cloned().collect();
    closed.sort();
    let why = if owed_seats.is_empty() {
        "nobody joined".to_string()
    } else if closed.is_empty() {
        format!("waiting on {}", owed_seats.join(", "))
    } else {
        format!("{} closed; waiting on {}", closed.join(", "), owed_seats.join(", "))
    };
    Life { state: "stalled".into(), why, idle_m, owed: owed_seats }
}

/// `meeting.wakes_of`: the times of this epoch's sealed stall wakes, not the words it prints — the `meld-stall` fact's
/// `about` naming `meld:<epoch>` on a row the meetings program wrote, at or after `since` (the epoch's last move).
pub fn wakes_of(rows: &[Row], epoch: i64, since: Option<i64>) -> Vec<i64> {
    let mut out = Vec::new();
    for row in rows {
        if row.get("from").and_then(Value::as_str) != Some(WAKE_SENDER) {
            continue;
        }
        let Some(field) = crate::tags::form(row) else { continue };
        let fact = field.iter().find(|item| {
            item.get("tag").and_then(Value::as_str) == Some("fact")
                && item.get("attrs").and_then(Value::as_object).is_some_and(|a| {
                    a.get("kind").and_then(Value::as_str) == Some("meld-stall")
                        && a.get("about").and_then(Value::as_str) == Some(format!("meld:{epoch}").as_str())
                })
        });
        let Some(fact) = fact else { continue };
        let is = fact.get("attrs").and_then(Value::as_object).and_then(|a| a.get("is")).and_then(Value::as_str).unwrap_or("");
        if !is.bytes().all(|b| b.is_ascii_digit()) || is.is_empty() {
            continue;
        }
        if let Some(at) = row_time(row.get("ts").and_then(Value::as_str)) {
            if since.is_none_or(|s| at >= s) {
                out.push(at);
            }
        }
    }
    out.sort_unstable();
    out
}

/// `meeting._rescuers`: seats a later stall wake (n >= 2) invited into this epoch to take it on: they stand in for a
/// party that went quiet (a help ask's answer may come from the seat a stall invited).
pub fn rescuers(rows: &[Row], epoch: i64) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for row in rows {
        if row.get("from").and_then(Value::as_str) != Some(WAKE_SENDER) {
            continue;
        }
        let Some(field) = crate::tags::form(row) else { continue };
        let meld_stall = field.iter().any(|item| {
            item.get("tag").and_then(Value::as_str) == Some("fact")
                && item.get("attrs").and_then(Value::as_object).is_some_and(|a| {
                    a.get("kind").and_then(Value::as_str) == Some("meld-stall")
                        && a.get("about").and_then(Value::as_str) == Some(format!("meld:{epoch}").as_str())
                        && a.get("is").and_then(Value::as_str).is_some_and(|is| {
                            !is.is_empty() && is.bytes().all(|b| b.is_ascii_digit()) && is.parse::<i64>().unwrap_or(0) >= 2
                        })
                })
        });
        if !meld_stall {
            continue;
        }
        for item in field {
            if item.get("tag").and_then(Value::as_str) == Some("ask") {
                if let Some(of) = item.get("attrs").and_then(Value::as_object).and_then(|a| a.get("of")).and_then(Value::as_str) {
                    out.insert(of.to_string());
                }
            }
        }
    }
    out
}

/// `meeting.next_wake`: (which wake is due now or None, when to look again or None). The first is due `stall_m` after
/// the meeting's last move, each later one `rewake_m` after the wake before it, and none past `count` or once the
/// meeting has ended: a stall wakes, it never polls.
pub fn next_wake(life: &Life, last: Option<i64>, wakes: &[i64], now: i64, n: &Norms, count: i64, rewake_m: i64) -> (Option<i64>, Option<f64>) {
    if matches!(life.state.as_str(), "agreed" | "abandoned" | "closed") || wakes.len() as i64 >= count || last.is_none() {
        return (None, None);
    }
    let last = last.unwrap_or(0);
    let due = if wakes.is_empty() { last + n.stall_m() * 60 } else { wakes[wakes.len() - 1] + rewake_m * 60 };
    if life.state == "stalled" && now >= due {
        let stage = wakes.len() as i64 + 1;
        return (Some(stage), (stage < count).then_some(now as f64 + rewake_m as f64 * 60.0));
    }
    (None, Some((due.max(last + n.stall_m() * 60)) as f64))
}

/// `hunk_lines(diff)`: (the added and context lines of a diff's hunk bodies, the paths it names).
pub fn hunk_lines(diff: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut lines, mut paths, mut in_hunk) = (BTreeSet::new(), BTreeSet::new(), false);
    for line in diff.lines() {
        if line.starts_with("diff --git") {
            in_hunk = false;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if line.starts_with("+++ ") || line.starts_with("--- ") {
            let p = line[4..].trim().to_string();
            let tail = p.split_once('/').map_or(p.clone(), |(_, t)| t.to_string());
            paths.insert(p);
            paths.insert(tail);
        } else if in_hunk && (line.is_empty() || line.starts_with('+') || line.starts_with(' ')) && line.trim().chars().count() > QUOTE_FLOOR {
            lines.insert(line[1..].trim().to_string());
        }
    }
    (lines, paths)
}

/// `_NUMBERED.match`: `^\s*\d+[.)]\s`.
fn numbered(block: &str) -> bool {
    let s = block.trim_start_matches(char::is_whitespace);
    let d = s.bytes().take_while(u8::is_ascii_digit).count();
    d > 0 && matches!(s.as_bytes().get(d), Some(b'.' | b')')) && s[d + 1..].starts_with(char::is_whitespace)
}

/// `_FINDING.split`: the text cut at each newline a numbered line follows.
fn findings(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c == '\n' && numbered(&text[i + 1..]) {
            out.push(&text[start..i]);
            start = i + 1;
        }
    }
    out.push(&text[start..]);
    out
}

/// `_QUOTED.findall`: each backticked run of at least QUOTE_FLOOR characters on one line.
fn quoted(block: &str) -> Vec<String> {
    let cs: Vec<char> = block.chars().collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < cs.len() {
        if cs[i] == '\u{60}' {
            let mut j = i + 1;
            while j < cs.len() && cs[j] != '\u{60}' && cs[j] != '\n' {
                j += 1;
            }
            if j < cs.len() && cs[j] == '\u{60}' && j - i > QUOTE_FLOOR {
                out.push(cs[i + 1..j].iter().collect());
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// What a numbered finding that quotes no line of the change is marked with, at the end of its first line.
const UNQUOTED: &str = "[no line of the change quoted]";

/// `quote_check_lines(text, lines, paths)`: (the whole text with every numbered finding that quotes no line of the
/// change marked, how many were marked). Nothing is cut: a reader sees what was said and what it does not rest on.
pub fn quote_check_lines(text: &str, lines: &BTreeSet<String>, paths: &BTreeSet<String>) -> (String, usize) {
    let (mut kept, mut unquoted) = (Vec::new(), 0);
    for block in findings(text) {
        let quotes: Vec<String> = quoted(block).into_iter().map(|q| q.trim().to_string()).filter(|q| !paths.contains(q)).collect();
        if !numbered(block) || quotes.iter().any(|q| lines.contains(q) || lines.iter().any(|l| l.contains(q.as_str()))) {
            kept.push(block.to_string());
        } else {
            unquoted += 1;
            let (first, rest) = block.split_at(block.find('\n').unwrap_or(block.len()));
            kept.push(format!("{first} {UNQUOTED}{rest}"));
        }
    }
    (kept.join("\n"), unquoted)
}

/// Is any block of `text` a numbered finding (`_NUMBERED.search(text) or _FINDING.search(text)`).
pub fn has_finding(text: &str) -> bool {
    numbered(text) || findings(text).len() > 1
}

/// The head line of the meeting timer's newest `[MELD e:<epoch>] REVEAL converge round ...): <n> diagnosis(es)` row with no
/// marked party turn after it. Only the timer's own first line counts, so party prose quoting REVEAL text ends nothing.
fn standing_reveal<'a>(spoken: &'a [Spoken], parties: &BTreeSet<String>) -> Option<&'a str> {
    let head = |r: &'a Spoken| {
        let line = r.text.lines().next().filter(|_| r.from == WAKE_SENDER)?.trim_end();
        let tagged = line.match_indices("[MELD e:").any(|(i, _)| {
            let after = &line[i + "[MELD e:".len()..];
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            digits > 0 && after[digits..].starts_with("] REVEAL converge round ")
        });
        (tagged && line.ends_with(" diagnosis(es)")).then_some(line)
    };
    let (idx, line) = spoken.iter().enumerate().rev().find_map(|(i, r)| Some((i, head(r)?)))?;
    (!spoken[idx + 1..].iter().any(|r| r.marker.is_some() && parties.contains(&r.from))).then_some(line)
}

/// Is a row a timer-posted auto-close (`door/stallwake.rs`)? Matches only `meetings`'s sealed
/// `<fact kind="meld-stall" ... is="closed" .../>` tag so party prose can never forge a close.
pub(crate) fn auto_close_why(from: &str, text: &str) -> Option<String> {
    if from != WAKE_SENDER {
        return None;
    }
    let els = crate::tags::parse(text).ok()??;
    let closed = els.iter().any(|(tag, attrs, _)| {
        tag == "fact"
            && attrs.iter().any(|(k, v)| k == "kind" && v == "meld-stall")
            && attrs.iter().any(|(k, v)| k == "is" && v == "closed")
    });
    if !closed {
        return None;
    }
    let body = els
        .iter()
        .find_map(|(tag, _, body)| (tag == "say").then(|| body.as_deref().unwrap_or("").trim().to_string()))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "closed by meeting timer".into());
    Some(body)
}

/// Did the meeting timer close this epoch (lead posted an outcome; only resting seats owed, or nobody objected) with no
/// subsequent marked party turn reviving it?
fn auto_closed(spoken: &[Spoken], parties: &BTreeSet<String>) -> Option<String> {
    let idx = spoken.iter().rposition(|r| auto_close_why(&r.from, &r.text).is_some())?;
    if spoken[idx + 1..]
        .iter()
        .any(|r| r.marker.is_some() && parties.contains(&r.from))
    {
        return None;
    }
    auto_close_why(&spoken[idx].from, &spoken[idx].text)
}

#[cfg(test)]
mod prod_panic_audit2_tests {
    use super::row_time;

    #[test]
    fn prod_panic_audit2_row_time_utf8_no_panic() {
        assert_eq!(row_time(Some("éééééééééé")), None);
        assert_eq!(row_time(Some("2026-01-01T00:00:0é")), None);
    }
}
