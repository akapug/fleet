//! ONE judge for every reader: `pending`'s owed flag, `owedasks`' re-tell gate, and the
//! comms leg's oldest-unanswered through `inbox::owed_batch` all ask [`owed_from`]; needs.rs's
//! `unanswered_max_s` judge keeps its own bar on the instant the batch hands it.

use crate::settings::Settings;
use fleetd_infra::time::{civil_from_days, days_from_civil, Zone};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

const ZONEINFO: &str = "/usr/share/zoneinfo";
/// `clock.zone`'s shipped default (fleetd-store shipped_fleet.json), as ownerclock reads it.
const DEFAULT_ZONE: &str = "America/Los_Angeles";
/// A named due farther than this from the row's own ts counts as none.
const DUE_WINDOW_S: i64 = 48 * 3600;

fn zone_cache() -> &'static Mutex<HashMap<String, Arc<Zone>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<Zone>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The IANA zone `name`, cached; UTC when it does not load (a due on a zone we cannot read keeps a
/// clock rather than failing the parse, as ownerclock's own loader reads).
fn named_zone(name: &str) -> Arc<Zone> {
    if let Ok(g) = zone_cache().lock() {
        if let Some(z) = g.get(name) {
            return Arc::clone(z);
        }
    }
    let zone = Arc::new(Zone::load(Path::new(ZONEINFO), name).unwrap_or_else(|_| Zone::utc()));
    if let Ok(mut g) = zone_cache().lock() {
        g.insert(name.to_owned(), Arc::clone(&zone));
    }
    zone
}

/// The zone name a due with no zone word reads on: `clock.zone`, default America/Los_Angeles.
pub fn zone_name(settings: &Settings) -> String {
    settings
        .lookup("clock.zone")
        .and_then(|v| v.as_str().map(|s| s.trim().to_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ZONE.to_owned())
}

/// The owner's clock a due with no zone word reads on: `clock.zone`, default America/Los_Angeles.
pub fn zone(settings: &Settings) -> Arc<Zone> {
    named_zone(&zone_name(settings))
}

/// The zone word a due may carry, as its IANA name; anything else leaves the owner's clock.
fn zone_named(word: &str) -> Option<&'static str> {
    Some(match word.to_ascii_lowercase().as_str() {
        "pt" | "pst" | "pdt" => "America/Los_Angeles",
        "mt" | "mst" | "mdt" => "America/Denver",
        "ct" | "cst" | "cdt" => "America/Chicago",
        "et" | "est" | "edt" => "America/New_York",
        "utc" | "ut" | "gmt" | "z" => "UTC",
        _ => return None,
    })
}

/// A byte cursor over the ASCII grammar of a due phrase; every read is ASCII-safe.
struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Cur<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    /// `word` at the cursor after whitespace, case-insensitive, on a word boundary; consumes on match only.
    fn lit(&mut self, word: &str) -> bool {
        self.ws();
        let w = word.as_bytes();
        if self.i + w.len() <= self.b.len()
            && self.b[self.i..self.i + w.len()].eq_ignore_ascii_case(w)
            && self
                .b
                .get(self.i + w.len())
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
        {
            self.i += w.len();
            return true;
        }
        false
    }

    /// An ASCII letter run after whitespace (`PT`, `please`), consumed either way.
    fn word(&mut self) -> Option<&'a str> {
        self.ws();
        let s = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_alphabetic() {
            self.i += 1;
        }
        (self.i > s).then(|| std::str::from_utf8(&self.b[s..self.i]).unwrap_or(""))
    }

    /// A digit run after whitespace.
    fn num(&mut self) -> Option<i64> {
        self.ws();
        let s = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i == s {
            return None;
        }
        std::str::from_utf8(&self.b[s..self.i]).ok()?.parse().ok()
    }
}

/// `M-D` or `M/D` after whitespace; rewound on miss or when no time can follow.
fn date(c: &mut Cur<'_>) -> Option<(i64, i64)> {
    let save = c.i;
    let mo = c.num()?;
    if c.i >= c.b.len() || !matches!(c.b[c.i], b'-' | b'/') {
        c.i = save;
        return None;
    }
    c.i += 1;
    let Some(d) = c.num() else {
        c.i = save;
        return None;
    };
    if c.i < c.b.len() && !c.b[c.i].is_ascii_whitespace() {
        c.i = save;
        return None;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        c.i = save;
        return None;
    }
    Some((mo, d))
}

/// `noon`, `midnight`, or `H[:MM] AM|PM` -> (hour 0-23, minute). The meridiem is required.
fn time(c: &mut Cur<'_>) -> Option<(i64, i64)> {
    if c.lit("noon") {
        return Some((12, 0));
    }
    if c.lit("midnight") {
        return Some((0, 0));
    }
    let h = c.num()?;
    if !(1..=12).contains(&h) {
        return None;
    }
    let mut mi = 0i64;
    if c.i < c.b.len() && c.b[c.i] == b':' {
        c.i += 1;
        match c.num() {
            Some(m) if (0..60).contains(&m) => mi = m,
            _ => return None,
        }
    }
    let h24 = if c.lit("am") {
        if h == 12 { 0 } else { h }
    } else if c.lit("pm") {
        if h == 12 { 12 } else { h + 12 }
    } else {
        return None;
    };
    Some((h24, mi))
}

/// What follows a `by`/`due`/`deadline` keyword: an optional date, a time, an optional zone word.
type When = (Option<(i64, i64)>, (i64, i64), Option<String>);

fn when(b: &[u8]) -> Option<When> {
    let mut c = Cur { b, i: 0 };
    c.lit("at"); // "due at 6 PM" reads the same
    let date = date(&mut c);
    let (h, mi) = time(&mut c)?;
    let zname = c.word().and_then(|w| zone_named(w)).map(str::to_owned);
    Some((date, (h, mi), zname))
}

/// The byte length of a due keyword standing as its own word at `i`, if one does.
fn keyword_at(b: &[u8], i: usize) -> Option<usize> {
    const WORDS: [&[u8]; 3] = [b"by", b"due", b"deadline"];
    let before_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
    if !before_ok {
        return None;
    }
    WORDS.iter().find_map(|w| {
        let end = i + w.len();
        (end <= b.len()
            && b[i..end].eq_ignore_ascii_case(w)
            && b.get(end).is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_')))
        .then_some(w.len())
    })
}

/// The Unix second the zone's wall `(y, mo, d, h, mi)` names.
fn wall(z: &Zone, y: i64, mo: i64, d: i64, h: i64, mi: i64) -> Option<i64> {
    let local = days_from_civil(y, mo, d)
        .checked_mul(86_400)?
        .checked_add(h.checked_mul(3600)?.checked_add(mi.checked_mul(60)?)?)?;
    Some(z.wall_to_utc(local))
}

pub fn hour_at(words: &str, now: i64, zone: &Zone) -> Option<i64> {
    let at = match fleetd_seats::lifecycle::parse_until(words, now as f64) {
        (Some(t), _) => t as i64,
        _ => {
            let mut c = Cur { b: words.as_bytes(), i: 0 };
            let date = date(&mut c);
            let save = c.i;
            let (h, mi) = time(&mut c).or_else(|| {
                c.i = save;
                let h = c.num()?;
                (c.b.get(c.i) == Some(&b':')).then(|| c.i += 1)?;
                let mi = c.num()?;
                ((0..24).contains(&h) && (0..60).contains(&mi)).then_some((h, mi))
            })?;
            let named = match c.word() {
                Some(w) => Some(named_zone(zone_named(w)?)),
                None => None,
            };
            c.ws();
            if c.i != c.b.len() {
                return None;
            }
            resolve(named.as_deref().unwrap_or(zone), date, h, mi, now)?
        }
    };
    (at > now).then_some(at)
}

/// The due a parsed when reads as, or None when it lies more than 48 h off `ts`. A bare time is the
/// NEXT occurrence of that wall clock at or after `ts` in the due's zone; a dated one the closest of
/// the three years around `ts`'s.
fn resolve(z: &Zone, date: Option<(i64, i64)>, h: i64, mi: i64, ts: i64) -> Option<i64> {
    match date {
        Some((mo, d)) => {
            let ty = z.date_at(ts).0;
            let mut best: Option<i64> = None;
            for yr in [ty - 1, ty, ty + 1] {
                if civil_from_days(days_from_civil(yr, mo, d)) != (yr, mo, d) {
                    continue;
                }
                let Some(cand) = wall(z, yr, mo, d, h, mi) else { continue };
                if best.is_none_or(|b| cand.abs_diff(ts) < b.abs_diff(ts)) {
                    best = Some(cand);
                }
            }
            best.filter(|c| c.abs_diff(ts) <= DUE_WINDOW_S as u64)
        }
        None => {
            let (y, mo, d) = z.date_at(ts);
            let mut cand = wall(z, y, mo, d, h, mi)?;
            if cand < ts {
                let (y2, m2, d2) = civil_from_days(days_from_civil(y, mo, d) + 1);
                cand = wall(z, y2, m2, d2, h, mi)?;
            }
            (cand >= ts && cand - ts <= DUE_WINDOW_S).then_some(cand)
        }
    }
}

/// The epoch second an ask's named due reads as, or None when its text names none that reads within
/// 48 h of `ts`. The first `by`/`due`/`deadline` phrase that parses and resolves wins.
pub fn due_epoch(text: &str, ts: i64, zone: &Zone) -> Option<i64> {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if let Some(klen) = keyword_at(b, i) {
            if let Some((date, (h, mi), zname)) = when(&b[i + klen..]) {
                let named = zname.map(|n| named_zone(&n));
                let z: &Zone = named.as_ref().map_or(zone, |a| &**a);
                if let Some(cand) = resolve(z, date, h, mi, ts) {
                    return Some(cand);
                }
            }
        }
        i += 1;
    }
    None
}

const SOFT_PHRASES: &[&str] = &[
    "no hurry",
    "no rush",
    "no need to rush",
    "no time pressure",
    "whenever",
    "any time",
    "anytime",
    "at your leisure",
    "take your time",
    "when convenient",
    "when you can",
    "when it suits",
    "no deadline",
    "later today",
    "sometime today",
    "end of day",
    "eod",
];

/// `phrase` standing as its own words inside `b`, case-insensitive on both edges.
fn has_phrase(b: &[u8], phrase: &str) -> bool {
    let p = phrase.as_bytes();
    if p.is_empty() || b.len() < p.len() {
        return false;
    }
    let edge = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    (0..=b.len() - p.len()).any(|i| {
        b[i..i + p.len()].eq_ignore_ascii_case(p)
            && (i == 0 || !edge(b[i - 1]))
            && (i + p.len() == b.len() || !edge(b[i + p.len()]))
    })
}

/// The soft day a soft phrase pushes the owed instant to: the END of the day the row was sent (the
/// next local midnight in the owner's zone), or of the next day when the text also says "tomorrow".
/// None when no soft phrase reads.
fn soft_day_end(text: &str, ts: i64, zone: &Zone) -> Option<i64> {
    let b = text.as_bytes();
    if !SOFT_PHRASES.iter().any(|p| has_phrase(b, p)) {
        return None;
    }
    let (y, mo, d) = zone.date_at(ts);
    let days = if has_phrase(b, "tomorrow") { 2 } else { 1 };
    let (y2, m2, d2) = civil_from_days(days_from_civil(y, mo, d) + days);
    wall(zone, y2, m2, d2, 0, 0)
}

/// The epoch second the row starts counting as owed with no seat context: its named due when one
/// reads, else the end of its soft day when it names one, else `ts + after_s`.
pub fn owed_from(text: &str, ts: i64, after_s: i64, zone: &Zone) -> i64 {
    owed_from_engaged(text, ts, after_s, after_s, zone, false)
}

pub fn owed_from_engaged(
    text: &str,
    ts: i64,
    after_s: i64,
    seen_after_s: i64,
    zone: &Zone,
    engaged: bool,
) -> i64 {
    if let Some(d) = due_epoch(text, ts, zone) {
        return d;
    }
    if let Some(e) = soft_day_end(text, ts, zone) {
        return e;
    }
    if engaged {
        return ts.saturating_add(seen_after_s.max(after_s));
    }
    ts.saturating_add(after_s)
}

/// Like `now >= owed_from_engaged(...) as f64`, evaluating both `zone()` and `engaged()` lazily:
/// - `zone()` runs ONLY if `text` contains a parseable due phrase needing a fallback zone or a soft phrase;
/// - `engaged()` runs ONLY if no due/soft phrase matched AND `now` falls strictly inside
///   `[ts + after_s, ts + seen_after_s.max(after_s))`.
pub fn is_owed_at_lazy(
    text: &str,
    ts: i64,
    now: f64,
    after_s: i64,
    seen_after_s: i64,
    mut zone: impl FnMut() -> Arc<Zone>,
    engaged: impl FnOnce() -> bool,
) -> bool {
    let b = text.as_bytes();
    for i in 0..b.len() {
        if let Some(klen) = keyword_at(b, i) {
            if let Some((date, (h, mi), zname)) = when(&b[i + klen..]) {
                let named = zname.map(|n| named_zone(&n));
                let fallback = named.is_none().then(&mut zone);
                let z: &Zone = match (&named, &fallback) {
                    (Some(a), _) | (None, Some(a)) => a,
                    (None, None) => unreachable!(),
                };
                if let Some(cand) = resolve(z, date, h, mi, ts) {
                    return now >= cand as f64;
                }
            }
        }
    }
    if SOFT_PHRASES.iter().any(|p| has_phrase(b, p)) {
        let z = zone();
        let (y, mo, d) = z.date_at(ts);
        let days = if has_phrase(b, "tomorrow") { 2 } else { 1 };
        let (y2, m2, d2) = civil_from_days(days_from_civil(y, mo, d) + days);
        if let Some(e) = wall(&z, y2, m2, d2, 0, 0) {
            return now >= e as f64;
        }
    }
    let min_from = ts.saturating_add(after_s) as f64;
    if now < min_from {
        return false;
    }
    let max_from = ts.saturating_add(seen_after_s.max(after_s)) as f64;
    if now >= max_from {
        return true;
    }
    !engaged()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::time::parse_ts_epoch;

    fn la() -> Arc<Zone> {
        named_zone(DEFAULT_ZONE)
    }

    fn at(text: &str, ts: &str) -> Option<i64> {
        due_epoch(text, parse_ts_epoch(ts).unwrap() as i64, &la())
    }

    #[test]
    fn each_due_form_reads_in_the_owners_zone() {
        let ts = "2026-12-24T08:33:27Z";
        let six_pm = parse_ts_epoch("2026-12-25T02:00:00Z").unwrap() as i64;
        assert_eq!(at("@a @b [ACT] by 12-24 6 PM PT, small: your finished work", ts), Some(six_pm));
        // "by 6 PM PT" with no date: the next 6 PM PT at or after the send (same PT day).
        assert_eq!(at("[ACT] by 6 PM PT, please", ts), Some(six_pm));
        assert_eq!(at("[ACT] by noon PT: the score target", ts), Some(parse_ts_epoch("2026-12-24T20:00:00Z").unwrap() as i64));
        assert_eq!(at("[ACT] due 10 AM PT, reply", ts), Some(parse_ts_epoch("2026-12-24T18:00:00Z").unwrap() as i64));
        // A date with no zone word reads on the owner's clock (PT here).
        assert_eq!(at("[ACT] by 12-24 noon: go", ts), Some(parse_ts_epoch("2026-12-24T20:00:00Z").unwrap() as i64));
        assert_eq!(at("[ACT] by 12-24 6 PM ET", ts), Some(parse_ts_epoch("2026-12-24T23:00:00Z").unwrap() as i64));
    }

    #[test]
    fn a_due_that_does_not_read_or_lies_48h_off_counts_as_none() {
        let ts = "2026-12-24T08:33:27Z";
        for text in [
            "[ACT] by Friday, please",
            "[ACT] by EOD",
            "[ACT] no deadline stated",
            "[ACT] by 12-30 6 PM PT", // ~6 days out: more than 48 h off the row's ts
            "[ACT] by 12-20 6 PM PT", // ~4 days back: more than 48 h off
            "[ACT] by 6-7 PM range",  // a range, not a due
            "[ACT] due whenever",
        ] {
            assert_eq!(at(text, ts), None, "{text}");
        }
        // Just inside the window still reads; just outside does not.
        assert!(at("[ACT] by 12-25 6 PM PT", ts).is_some(), "12-25 6 PM PT is ~41 h out — inside 48 h");
        assert_eq!(at("[ACT] by 12-26 6 PM PT", ts), None, "12-26 6 PM PT is ~65 h out — over 48 h");
    }

    #[test]
    fn owed_from_is_the_due_or_ts_plus_after() {
        let ts = parse_ts_epoch("2026-12-24T08:33:27Z").unwrap() as i64;
        let z = la();
        assert_eq!(owed_from("[ACT] by 12-24 6 PM PT", ts, 1800, &z), parse_ts_epoch("2026-12-25T02:00:00Z").unwrap() as i64);
        assert_eq!(owed_from("[ACT] no due here", ts, 1800, &z), ts + 1800);
        assert_eq!(owed_from("[ACT] by Friday", ts, 1800, &z), ts + 1800);
    }

    #[test]
    fn a_bare_time_is_the_next_occurrence_not_a_past_one() {
        let ts = parse_ts_epoch("2026-12-24T21:00:00Z").unwrap() as i64;
        let z = la();
        assert_eq!(due_epoch("[ACT] by noon PT", ts, &z), Some(parse_ts_epoch("2026-12-25T20:00:00Z").unwrap() as i64));
        let early = parse_ts_epoch("2026-12-24T10:00:00Z").unwrap() as i64;
        assert_eq!(due_epoch("[ACT] by 6 PM PT", early, &z), Some(parse_ts_epoch("2026-12-25T02:00:00Z").unwrap() as i64));
    }

    #[test]
    fn a_soft_phrase_is_owed_from_the_end_of_that_day_not_30_minutes() {
        let ts = parse_ts_epoch("2026-12-24T08:33:27Z").unwrap() as i64;
        let z = la();
        let end_of_day = parse_ts_epoch("2026-12-25T08:00:00Z").unwrap() as i64;
        for text in [
            "@a @b [ACT] with A or C, no hurry",
            "@a [ACT] any time today, small: your finished work",
            "@a [ACT] no rush on this one",
            "@a [ACT] whenever you get to it",
            "@a [ACT] at your leisure",
            "@a [ACT] no deadline, reply when convenient",
            "@a [ACT] by EOD, the score target",
        ] {
            assert_eq!(owed_from(text, ts, 1800, &z), end_of_day, "{text}");
        }
        assert_eq!(
            owed_from("@a [ACT] no hurry, any time tomorrow", ts, 1800, &z),
            parse_ts_epoch("2026-12-26T08:00:00Z").unwrap() as i64
        );
        // An explicit due still wins over a soft phrase beside it: the clock time is the firmer word.
        assert_eq!(
            owed_from("@a [ACT] by 12-24 6 PM PT, no hurry", ts, 1800, &z),
            parse_ts_epoch("2026-12-25T02:00:00Z").unwrap() as i64
        );
        // No soft phrase, no due: the usual span stands.
        assert_eq!(owed_from("@a [ACT] answer me", ts, 1800, &z), ts + 1800);
        // A soft word inside a longer word is no phrase ("anytime" needs its own boundary too).
        assert_eq!(owed_from("@a [ACT] answer me wheneverpossible", ts, 1800, &z), ts + 1800);
    }
}
