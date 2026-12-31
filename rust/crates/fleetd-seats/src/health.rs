//! ## The one property: a reader never collapses
//!
//! Every sensor answers one of THREE things, [`Reading`]: [`Reading::Healthy`] (measured, and fine),
//! [`Reading::Unwell`] (measured, and a fault, carrying the words a page would print) or
//! [`Reading::Unknown`] (the instrument did not answer, naming why). There is NO `bool` that means
//! "is this seat healthy": an unread proxy stat is `Unknown`, never `Healthy`. A caller can always
//! tell "unwell" from "could not tell", and the two never compare equal.
//!
//! ## Scope

// ---------------------------------------------------------------------------------------------------
// The three-way reading
// ---------------------------------------------------------------------------------------------------

/// A sensor's answer: measured and fine, measured and faulty, or not measured at all.
///
/// This is the module's one vocabulary for "how is this seat". It is deliberately NOT a `bool`: a
/// seat whose proxy stat did not read is [`Reading::Unknown`], and a caller that treated that as
/// `Healthy` would page nobody for a seat it could not see (the class this module exists to refuse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    /// Measured, and nothing is wrong.
    Healthy,
    Unwell(String),
    Unknown(String),
}

impl Reading {
    /// Did the sensor measure the seat at all? `Unknown` did not.
    pub fn is_read(&self) -> bool { !matches!(self, Reading::Unknown(_)) }

    /// Is the seat measured AND faulty? The only answer that opens an episode.
    pub fn is_unwell(&self) -> bool { matches!(self, Reading::Unwell(_)) }

    /// The reason the sensor did not read, or `None` when it did.
    pub fn why(&self) -> Option<&str> {
        match self {
            Reading::Unknown(why) => Some(why),
            _ => None,
        }
    }
}


/// The seat passes' clocks, sign words and sign readers: one home in duty 5, which the Tick, the page and the fold share.
pub use fleetd_bones::seat_passes::{clock_day_hm, clock_hm};
pub use fleetd_bones::seat_passes::health::{is_upstream_overload, oversize_of, refusal_of, HOLD_CLASS, OVERSIZE_CLASS, SPINNER_SAYS};
pub use crate::agy_signin::{
    active_agy_signin_refusal, agy_login_refusal_text, agy_pane_login_refusal, agy_seat_home,
    agy_signin_path, clear_agy_signin_refusal, is_agy_record, record_agy_signin_refusal,
    AgySignInRefusal, AGY_SIGNIN_RECORD, NEEDS_SIGNIN,
};

pub const GATE_HEADER: &str = "X-Fleet-Keygate";

pub fn gate(text: &str) -> Option<String> {
    if text.is_empty() { return None; }
    if text.contains(GATE_HEADER) { return Some("keygate".to_owned()); }
    for head in ["[fleet proxy: ", "[fleet proxy: "] {
        let mut at = text.find(head);
        while let Some(pos) = at {
            let start = pos + head.len();
            let end = match text[start..].find(']') {
                Some(e) => start + e,
                None => break,
            };
            let label = &text[start..end];
            if !label.is_empty() && !label.starts_with("relayed from ") && !label.starts_with("local refusal") {
                return Some(label.to_owned());
            }
            at = text[end..].find(head).map(|e| end + e);
        }
    }
    None
}

pub fn terminal(text: &str, header: Option<&str>) -> Option<&'static str> {
    if let Some(h) = header {
        if h.trim().to_lowercase() == "oversize" { return Some("oversize"); }
    }
    if let Some(label) = gate(text) {
        if label.starts_with("request over the ") { return Some("oversize"); }
    }
    None
}

pub use fleetd_bones::seat_passes::health::refusal_code;

pub fn wait_in(text: &str) -> Option<i64> {
    // _RESETS_S: `resets_in_seconds\W+(\d+)|retry[- ]after\W+(\d+)`, case-insensitive.
    if let Some(n) = find_after_number(text, &["resets_in_seconds", "retry after", "retry-after", "retry_after"]) {
        return Some(n);
    }
    // _RESETS_IN: `resets in ((?:\d+\s*[dhms]\s*)+)`, then sum spans.
    let lower = text.to_lowercase();
    span(after(&lower, "resets in ")?).map(|(s, _)| s)
}

fn after<'a>(text: &'a str, head: &str) -> Option<&'a str> { text.find(head).map(|at| &text[at + head.len()..]) }

/// The seconds a run of `3h 4m` spans opening `tail` adds up to, and what follows it. None: it opens with none, or with
/// more than a clock holds.
fn span(tail: &str) -> Option<(i64, &str)> {
    let (mut rest, mut total) = (tail.trim_start(), None::<i64>);
    loop {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 { return total.map(|total| (total, rest)); }
        // Match the whole unit: "2 days 3 hours" is not just two days, and months are not minutes.
        let suffix = rest[digits..].trim_start();
        let n = suffix.bytes().take_while(u8::is_ascii_alphabetic).count();
        let mult = match &suffix[..n] {
            "d" | "day" | "days" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => return None,
        };
        total = Some(total.unwrap_or(0).checked_add(rest[..digits].parse::<i64>().ok()?.checked_mul(mult)?)?);
        rest = suffix[n..].trim_start();
    }
}

/// When the wait a refusal recorded at `at` states is over: the vendor's (`resets in 4d 10h`), counted from when the vendor
/// said it where a proxy repeats its answer (`cached 4h32m14s ago: ...`), or the proxy's own for its credential
/// (`cooling down (reset in 19h27m46s)`), whichever is later: the seat is served again only when both have passed.
pub fn stated_end(text: &str, at: f64) -> Option<f64> {
    let lower = text.to_lowercase();
    let heard = || {
        let (age, rest) = span(after(&lower[..lower.find("resets in ")?], "cached ")?)?;
        rest.starts_with("ago").then_some(age)
    };
    let vendor = wait_in(text).map(|s| at + s as f64 - heard().unwrap_or(0) as f64);
    let proxy = after(&lower, "reset in ").and_then(span).map(|(s, _)| at + s as f64);
    vendor.into_iter().chain(proxy).reduce(f64::max)
}

pub fn rfc3339(stamp: &str) -> Option<f64> {
    let b = stamp.as_bytes();
    let num = |at: usize, n: usize| -> Option<i64> {
        let s = stamp.get(at..at + n)?;
        if s.bytes().all(|c| c.is_ascii_digit()) { s.parse().ok() } else { None }
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d, h, mi, s) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let (mut i, mut micros) = (19, 0i64);
    if b[i] == b'.' {
        let digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if !(1..=9).contains(&digits) { return None; }
        micros = format!("{:0<6}", &stamp[i + 1..i + 1 + digits.min(6)]).parse().ok()?;
        i += 1 + digits;
    }
    let offset = match &stamp[i..] {
        "Z" | "z" => 0,
        z if z.len() == 6 && matches!(b[i], b'+' | b'-') && b[i + 3] == b':' => {
            let (oh, om) = (num(i + 1, 2)?, num(i + 4, 2)?);
            if oh >= 24 || om >= 60 { return None; }
            (if b[i] == b'-' { -1 } else { 1 }) * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    if y < 1 || h > 23 || mi > 59 || s > 59 { return None; }
    let days = fleetd_infra::time::days_from_civil(y, mo, d);
    if !(1..=12).contains(&mo) || fleetd_infra::time::civil_from_days(days) != (y, mo, d) { return None; }
    Some((days * 86_400 + h * 3600 + mi * 60 + s - offset) as f64 + micros as f64 / 1e6)
}

const STATED_AT_RE: &str = r"(?i)\bresets?\s+at\s+(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}(?::\d{2})?)(?:\.\d+)?";

#[derive(Debug, Clone, PartialEq)]
pub struct StatedReset {
    pub at: Option<f64>,
    pub zone: Option<String>,
    pub why: String,
}

pub fn stated_reset(text: &str, zone: Option<&str>, now: f64) -> StatedReset {
    stated_reset_in(text, zone, now, std::path::Path::new(ZONEINFO_DIR))
}

/// [`stated_reset`] with its zones read from `zoneinfo` (fleetd-planner's `clock.zoneinfo_dir`): the one reader of a
/// stated reset, which the planner's key429 wall also calls.
pub fn stated_reset_in(text: &str, zone: Option<&str>, now: f64, zoneinfo: &std::path::Path) -> StatedReset {
    let unknown = |why: String| StatedReset { at: None, zone: None, why };
    let Some(m) = fleetd_infra::regex::python(STATED_AT_RE).ok().and_then(|rx| rx.captures(text).map(|c| {
        let whole = c.get(0).unwrap();
        (whole.as_str().trim().to_owned(), whole.end(), c.get(1).unwrap().as_str().to_owned(), c.get(2).unwrap().as_str().to_owned())
    })) else {
        return unknown("the refusal states no reset instant this reader can read".into());
    };
    let (said, end, date, clock) = m;
    let clock = if clock.matches(':').count() == 2 { clock } else { format!("{clock}:00") };
    let naive = fleetd_infra::time::parse_date(&date).and_then(|(y, mo, d)| {
        let hms: Vec<i64> = clock.split(':').filter_map(|p| p.parse().ok()).collect();
        let days = fleetd_infra::time::days_from_civil(y, mo, d);
        (hms.len() == 3 && hms[0] < 24 && hms[1] < 60 && hms[2] < 60 && fleetd_infra::time::civil_from_days(days) == (y, mo, d))
            .then(|| (y, mo, d, hms[0], hms[1], hms[2]))
    });
    let Some((y, mo, d, h, mi, s)) = naive else {
        return unknown(format!("the refusal's reset instant is no date ({said})"));
    };
    let token = fleetd_infra::regex::python(ZONE_TOKEN_RE).ok()
        .and_then(|rx| rx.captures(&text[end..]).and_then(|c| c.get(1).map(|t| t.as_str().to_owned())));
    let wall = fleetd_infra::time::days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s;
    let (at, name) = match token {
        Some(off) if ["Z", "UTC", "GMT"].contains(&off.to_ascii_uppercase().as_str()) => (wall as f64, "UTC".to_owned()),
        Some(off) => {
            let ob = off.as_bytes();
            let fixed = (off.len() == 5 || off.len() == 6) && matches!(ob[0], b'+' | b'-')
                && (off.len() == 5 || ob[3] == b':')
                && off[1..].bytes().filter(|c| *c != b':').count() == 4 && off[1..].bytes().all(|c| c.is_ascii_digit() || c == b':');
            let parts = fixed.then(|| (off[1..3].parse::<i64>().ok(), off[off.len() - 2..].parse::<i64>().ok()));
            match parts {
                Some((Some(oh), Some(om))) if oh < 24 && om < 60 => {
                    ((wall - (if ob[0] == b'-' { -1 } else { 1 }) * (oh * 3600 + om * 60)) as f64, off.clone())
                }
                _ => return unknown(format!(
                    "the refusal's reset instant ({said}) names a zone this reader cannot read ({off}), so its instant is UNKNOWN"
                )),
            }
        }
        None => {
            let Some(z) = zone.filter(|z| !z.is_empty()) else {
                return unknown(format!(
                    "the refusal's reset instant ({said}) names no zone and its vendor's zone is not named (seats.vendor_reset_zone), so its instant is UNKNOWN"
                ));
            };
            let Ok(tz) = fleetd_infra::time::Zone::load(zoneinfo, z) else {
                return unknown(format!("the vendor's zone is one zoneinfo cannot load ({z})"));
            };
            let Some(at) = local_to_utc(&tz, y, mo, d, h, mi) else {
                return unknown(format!("the refusal's reset instant is no date ({said})"));
            };
            (at + s as f64, z.to_owned())
        }
    };
    if at <= now {
        return StatedReset { at: None, zone: Some(name), why: format!("the refusal's stated reset {} has passed", crate::pytext::epoch_ts(at)) };
    }
    let why = format!("the vendor states it resets {} ({said} read in {name})", crate::pytext::epoch_ts(at));
    StatedReset { at: Some(at), zone: Some(name), why }
}

fn until_stamp(text: &str) -> Option<&str> {
    let mut from = 0;
    while let Some(pos) = text[from..].find("until") {
        let at = from + pos;
        from = at + "until".len();
        if text[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') { continue; }
        let rest = &text[from..];
        let stamp = rest.trim_start();
        if stamp.len() == rest.len() { continue; }
        let token = stamp.split(char::is_whitespace).next().unwrap_or("");
        let tb = token.as_bytes();
        if tb.len() < 5 || !tb[..4].iter().all(u8::is_ascii_digit) || tb[4] != b'-' { continue; }
        return Some(token.strip_suffix([';', ',', ')', ':']).filter(|t| t.len() >= 5).unwrap_or(token));
    }
    None
}

struct ResetClock {
    hour: i64,
    minute: i64,
    zone: Option<String>,
    end: usize,
    raw: String,
    is_dated: bool,
    is_at: bool,
    date_ymd: Option<(i64, i64, i64)>,
}

/// Decode the pane and refusal clock once; their rules for a past clock differ.
fn reset_clock(wall: &str, dated_rx: &fleetd_infra::regex::Regex, clock_rx: &fleetd_infra::regex::Regex) -> Result<Option<ResetClock>, String> {
    let dated_cap = dated_rx.captures(wall);
    let clock_cap = if dated_cap.is_none() { clock_rx.captures(wall) } else { None };
    if dated_cap.is_none() && clock_cap.is_none() { return Ok(None); }
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let (hour_raw, minute, half, zone, m_end, m_raw, is_dated, is_at, date_ymd) = if let Some(c) = dated_cap {
        let mo = c.get(1).and_then(|m| MONTHS.iter().position(|w| w.eq_ignore_ascii_case(m.as_str()))).map(|i| (i + 1) as i64);
        let d = c.get(2).and_then(|m| m.as_str().parse::<i64>().ok());
        (
            c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
            c.get(4).and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
            c.get(5).map(|m| m.as_str().to_ascii_lowercase()).unwrap_or_default(),
            c.get(6).map(|m| m.as_str().trim().to_owned()),
            c.get(0).unwrap().end(), c.get(0).unwrap().as_str().trim().to_owned(),
            true, false, mo.zip(d).map(|(mo, d)| (0, mo, d)),
        )
    } else {
        let c = clock_cap.unwrap();
        let ymd = c.name("y").zip(c.name("mo")).zip(c.name("d")).map(|((y, mo), d)| (
            y.as_str().parse().unwrap_or(0), mo.as_str().parse().unwrap_or(0), d.as_str().parse().unwrap_or(0),
        ));
        (
            c.name("h").and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
            c.name("m").and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
            c.name("half").map(|m| m.as_str().to_ascii_lowercase()).unwrap_or_default(),
            c.name("zone").map(|m| m.as_str().trim().to_owned()),
            c.get(0).unwrap().end(), c.get(0).unwrap().as_str().trim().to_owned(),
            false, c.name("at").is_some() || c.name("at2").is_some(), ymd,
        )
    };
    if !(1..=12).contains(&hour_raw) || !(0..=59).contains(&minute) {
        return Err(format!("the reset clause names no wall clock ({m_raw})"));
    }
    let hour = (if hour_raw == 12 { 0 } else { hour_raw }) + if half == "p" { 12 } else { 0 };
    Ok(Some(ResetClock { hour, minute, zone, end: m_end, raw: m_raw, is_dated, is_at, date_ymd }))
}

/// How far behind the ending a printed reset clock may be and still be the one that just passed.
const JUST_PASSED_S: f64 = 3600.0;
const HALF_DAY_S: f64 = 43_200.0;

/// The instant a clock with no date names at `now`, the one dating every reader of one shares ([`next_reset_clock`],
/// both clock forms of [`pane_reset`]). Yesterday's when it passed within [`JUST_PASSED_S`] (read across midnight);
/// else today's, unless that passed `stays_passed_s` or more ago, which makes it tomorrow's.
fn bare_clock(tz: &fleetd_infra::time::Zone, hour: i64, minute: i64, now: f64, stays_passed_s: f64) -> Option<f64> {
    use fleetd_infra::time::{civil_from_days, days_from_civil};
    let (year, month, day) = tz.date_at(now.floor() as i64);
    if !(1..=9999).contains(&year) { return None; }
    let on = |add: i64| {
        let (y, m, d) = civil_from_days(days_from_civil(year, month, day) + add);
        local_to_utc(tz, y, m, d, hour, minute)
    };
    if let Some(at) = on(-1).filter(|at| now - at < JUST_PASSED_S) { return Some(at); }
    on(0).filter(|at| now - at < stays_passed_s).or_else(|| on(1))
}

/// A short clock in an error is relative to the observation, unlike a pane that can stay up past its reset.
/// Share the pane grammars, but choose the next local day/year before converting (tomorrow's offset can differ).
fn next_reset_clock(clause: &str, now: f64, fallback: Option<&str>) -> Option<f64> {
    use fleetd_infra::time::Zone;
    let dated = fleetd_infra::regex::python(DATED_RESET_RE).ok()?;
    let clock = fleetd_infra::regex::python(RESET_CLOCK_RE).ok()?;
    let ResetClock { hour, minute, zone: printed, end, raw, is_dated, date_ymd, .. } = reset_clock(clause, &dated, &clock).ok()??;
    if !clause.starts_with(&raw) || (is_dated && date_ymd.is_none()) { return None; }
    let tail = &clause[end..];
    let name = if let Some(zone) = printed.as_deref() {
        zone.trim()
    } else if let Some(token) = fleetd_infra::regex::python(ZONE_TOKEN_RE).ok()?.captures(tail) {
        if !matches!(token[1].to_ascii_uppercase().as_str(), "UTC" | "GMT" | "Z") { return None; }
        "UTC"
    } else {
        if tail.trim_start().starts_with(['(', '+', '-']) { return None; }
        fallback?
    };
    let tz = Zone::load(std::path::Path::new(ZONEINFO_DIR), name).ok()?;
    let (year, _, _) = tz.date_at(now.floor() as i64);
    if !(1..=9999).contains(&year) { return None; }
    // The ending is stamped after the provider answered: a clock just behind it is the reset that just passed (the
    // caller reads it as passed), never the same clock tomorrow; a page's month and day name the nearest such date,
    // so "Jan 2" read on Dec 31 is next year's and a date just behind is not a year's rest.
    let at = match date_ymd {
        Some((_, m, d)) if is_dated => {
            let gap = |y: i64| local_to_utc(&tz, y, m, d, hour, minute).map_or(f64::INFINITY, |at| (at - now).abs());
            let y = ((year - 1)..=(year + 1)).min_by(|a, b| gap(*a).total_cmp(&gap(*b)))?;
            local_to_utc(&tz, y, m, d, hour, minute)?
        }
        Some((y, m, d)) => local_to_utc(&tz, y, m, d, hour, minute)?,
        None => bare_clock(&tz, hour, minute, now, JUST_PASSED_S)?,
    };
    // Zone::wall_to_utc resolves spring gaps with the old offset. A skipped clock is not an instant.
    ((at as i64 + tz.offset_at(at as i64)).rem_euclid(86_400) == hour * 3600 + minute * 60).then_some(at)
}

/// THE ONE RESET READING (wall refactor step 2a, docs-scratch/wall-model-1221.md): what a wall's own words say of its end.
#[derive(Debug, Clone, PartialEq)]
pub enum Reset {
    NoWall,
    Undated { banner: String },
    Dated(f64),
}

/// A pane's wall read ([`pane_reset`], [`current_wall`]) as its [`Reset`].
pub fn reset_of(read: &WallReset) -> Reset {
    match (&read.banner, read.at, read.stated) {
        (None, _, _) => Reset::NoWall,
        (Some(_), Some(at), _) => Reset::Dated(at),
        (Some(_), None, Some(at)) if read.passed => Reset::Dated(at),
        (Some(banner), _, _) => Reset::Undated { banner: banner.clone() },
    }
}

pub fn reset_of_text(text: &str, now: f64, zone: Option<&str>) -> Reset {
    text_reset(text, now, zone, true)
}

pub fn dated_wait(text: &str, now: f64, zone: Option<&str>) -> (Option<f64>, Option<String>) {
    ahead(reset_of_text(text, now, zone), now)
}

fn ahead(reset: Reset, now: f64) -> (Option<f64>, Option<String>) {
    match reset {
        Reset::Dated(at) if at > now => (Some(at), None),
        Reset::Undated { banner } => (None, Some(banner)),
        Reset::Dated(_) | Reset::NoWall => (None, None),
    }
}

/// Turn endings already combine durations with the proxy's own deadline in `stated_end`.
/// Only calendar deadlines get the configured grace there. Both readers reject malformed waits.
fn text_reset(text: &str, now: f64, zone: Option<&str>, include_duration: bool) -> Reset {
    if let Some(stamp) = until_stamp(text) {
        return match rfc3339(stamp) {
            Some(at) => Reset::Dated(at),
            None => Reset::Undated { banner: format!(
                "its dated wait (until {}) is no instant this reader can read",
                stamp.chars().take(40).collect::<String>()
            ) },
        };
    }
    if fleetd_infra::regex::python(STATED_AT_RE).is_ok_and(|rx| rx.is_match(text)) {
        // Read with no clock, so a stamp that passed is its instant, not "passed".
        let got = stated_reset(text, zone, f64::NEG_INFINITY);
        return got.at.map_or(Reset::Undated { banner: got.why }, Reset::Dated);
    }
    let short = fleetd_infra::regex::python(r"(?i)\bresets\s+(?:(in\b)|at\b|(?:[a-z]{3}\s+)?[0-9])").unwrap();
    for c in short.captures_iter(text) {
        let at = if let Some(prefix) = c.get(1) {
            let seconds = span(&text[prefix.end()..].to_ascii_lowercase()).map(|(s, _)| s);
            if !include_duration && seconds.is_some() { continue; }
            // A proxy repeats the vendor's words late and adds its own cooldown: [`stated_end`] reads both.
            seconds.and_then(|_| stated_end(text, now))
        } else {
            next_reset_clock(&text[c.get(0).unwrap().start()..], now, zone)
        };
        return match at {
            Some(at) if at.is_finite() => Reset::Dated(at),
            _ => Reset::Undated { banner: "the refusal's reset names no readable duration or zoned clock".into() },
        };
    }
    if include_duration {
        if let Some(read) = fleetd_infra::regex::python(COUNTDOWN_RE).ok().and_then(|rx| countdown(&rx, text, now)) {
            return reset_of(&read);
        }
        if let Some(s) = wait_in(text).filter(|_| text.contains("resets_in_seconds")) {
            return Reset::Dated(now + s as f64);
        }
    }
    Reset::NoWall
}

const VENDOR_DAILY_WALL_RE: &str =
    r"(?i)free (?:usage )?limit reached|FreeUsageLimitError|you(?:'|\u{2019})?ve used today(?:'|\u{2019})?s free messages|quota exhausted";
const WINDOW_WORD_RE: &str = r"daily|weekly|monthly|billing cycle|\d-(?:hour|day|week|month)";

pub fn wall_of(text: &str, at: f64, zone: Option<&str>) -> Option<f64> {
    if !at.is_finite() { return None; }
    let low = text.to_ascii_lowercase();
    let cooled = after(&low, "are in cooldown:").and_then(|t| after(t, "reason=quota")).and_then(|t| span(after(t, "remaining=")?));
    let end = if let Some((s, _)) = cooled {
        Some(at + s as f64)
    } else if low.contains("local refusal") || low.contains("nothing sent upstream") {
        let rate = low.contains("rate limit") || low.contains("per minute") || low.contains("too many requests");
        let balance = ["insufficient balance", "insufficient credit", "out of credits"].iter().any(|w| low.contains(w));
        let windowed = fleetd_infra::regex::python(WINDOW_WORD_RE).is_ok_and(|rx| rx.is_match(&low));
        if !low.contains("cooling down (reset in ") || (rate && !windowed) || balance { return None; }
        stated_end(text, at)
    } else {
        match reset_of_text(text, at, zone) {
            Reset::Dated(end) => Some(end),
            Reset::Undated { .. } => None,
            Reset::NoWall => Some(pane_reset(text, at, Some(VENDOR_DAILY_WALL_RE), zone, None)).filter(|r| !r.passed).and_then(|r| r.at),
        }
    };
    end.filter(|end| end.is_finite() && *end > at)
}

/// Match `<head>\W+(\d+)` after any of `heads` (case-insensitive), returning the number.
fn find_after_number(text: &str, heads: &[&str]) -> Option<i64> {
    let lower = text.to_lowercase();
    for head in heads {
        if let Some(at) = lower.find(head) {
            let mut rest = &lower[at + head.len()..];
            rest = rest.trim_start_matches(|c: char| !c.is_ascii_digit() && !c.is_alphanumeric());
            // `\W+` = one or more non-word chars; require at least one separator already trimmed.
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                if let Ok(n) = digits.parse::<i64>() { return Some(n); }
            }
        }
    }
    None
}


pub const FOLDER_GONE: &str = "its folder is gone";

/// Whether `text` is a [`FOLDER_GONE`] reading (with or without `: PATH`).
pub fn is_folder_gone_reading(text: &str) -> bool {
    text == FOLDER_GONE || text.starts_with(&format!("{FOLDER_GONE}: "))
}

/// Strip leading whitespace, box-drawing, bullets and warning glyphs from a pane row.
fn trim_pane_lead(line: &str) -> &str {
    let lead = |c: char| {
        c.is_whitespace()
            || ('\u{2500}'..='\u{259f}').contains(&c)
            || matches!(c, '\u{2715}' | '\u{2716}' | '\u{2717}' | '\u{2718}' | '\u{26a0}' | '\u{2022}' | '\u{25cf}' | '\u{23bf}' | '\u{fe0f}')
    };
    line.trim_start_matches(lead)
}

/// Whether `line` opens a vendor CLI's own folder-gone turn failure (never chat prose quoting the sentence).
fn opens_folder_gone(line: &str) -> bool {
    let low = trim_pane_lead(line).to_ascii_lowercase();
    low.starts_with("turn failed")
        || low.starts_with("this session's folder no longer exists")
        || low.starts_with("session's folder no longer exists")
        || low.starts_with("error:")
}

/// Whether `row` is CLI chrome, composer prompt, or shortcut footer allowed below a current folder-gone failure.
fn is_prompt_or_chrome(row: &str) -> bool {
    let t = row.trim();
    t.is_empty()
        || chrome_rule(t)
        || is_box_edge(t)
        || rules_off(t)
        || is_composer(t)
        || t.to_ascii_lowercase().starts_with("? for shortcuts")
        || matches!(t.chars().next(), Some('\u{276d}' | '\u{276f}'))
}

/// Extract the missing absolute folder path from a folder-gone error block, if the CLI printed one.
fn extract_gone_path(block: &str) -> Option<String> {
    fn clean(tok: &str) -> &str {
        tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '.' | ',' | ';' | ')' | ']'))
    }
    let low = block.to_ascii_lowercase();
    if let Some(at) = low.rfind("exists:") {
        let after = block[at + "exists:".len()..].trim();
        let path: String = after.split_whitespace().next().map(clean).unwrap_or("").to_owned();
        if path.starts_with('/') && path.len() > 1 {
            return Some(path);
        }
    }
    block
        .split_whitespace()
        .rev()
        .map(clean)
        .find(|t| t.starts_with('/') && t.len() > 1)
        .map(str::to_owned)
}

pub fn pane_folder_gone(tail: &str) -> Option<String> {
    const WINDOW: usize = 24;
    let mut rows: Vec<String> = tail
        .lines()
        .rev()
        .map(strip_ansi)
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .take(WINDOW)
        .collect();
    rows.reverse();
    if rows.is_empty() {
        return None;
    }
    let phrase = "session's folder no longer exists";
    let start = (0..rows.len()).rev().find(|&i| {
        if !opens_folder_gone(&rows[i]) {
            return false;
        }
        let end = (i + 3).min(rows.len());
        let joined = rows[i..end].join(" ").to_ascii_lowercase();
        joined.contains(phrase)
    })?;
    // Collect wrapped continuation lines belonging to this error message (until chrome/composer or 4 lines).
    let mut block_end = start + 1;
    let mut block = rows[start].clone();
    while block_end < rows.len() && block_end < start + 4 {
        let next = &rows[block_end];
        if is_prompt_or_chrome(next) || is_spinner(next) || is_busy(next) || crate::agy_signin::working_line(next) {
            break;
        }
        let join_tight = block.ends_with('/') || (block.contains("exists:") && !block.ends_with(':') && !next.contains(' ') && !next.starts_with('/'));
        if !join_tight {
            block.push(' ');
        }
        block.push_str(next);
        block_end += 1;
    }
    let below = &rows[block_end..];
    if below.iter().any(|r| is_spinner(r) || is_busy(r) || crate::agy_signin::working_line(r)) {
        return None;
    }
    let newer = below.iter().filter(|r| !is_prompt_or_chrome(r)).count();
    if newer > WALL_WRAP_LINES {
        return None;
    }
    match extract_gone_path(&block) {
        Some(path) => Some(format!("{FOLDER_GONE}: {path}")),
        None => Some(FOLDER_GONE.to_owned()),
    }
}

fn is_api_error(line: &str) -> bool {
    let lower = line.to_lowercase();
    if let Some(at) = lower.find("api error:") { return line[at + "api error:".len()..].trim_start().chars().next().is_some(); }
    false
}

/// Match the login-prompt screen (`Please run /login|Invalid API key|Select login method`, plus `agy` sign-in refusals
/// starting the line after `trim_warning_prefix`).
fn is_login(line: &str) -> bool {
    let l = line.to_lowercase();
    l.contains("please run /login")
        || l.contains("invalid api key")
        || l.contains("select login method")
        || crate::agy_signin::agy_signin_line_refusal(line).is_some()
}

/// Match the connection-error screen (`Connection error|ECONNREFUSED|ENOTFOUND|socket hang up`).
fn is_conn(line: &str) -> bool {
    let l = line.to_lowercase();
    l.contains("connection error")
        || line.contains("ECONNREFUSED")
        || line.contains("ENOTFOUND")
        || l.contains("socket hang up")
}

/// Match the crash screen (`Segmentation fault|Traceback ...|panicked at|FATAL ERROR`).
fn is_crash(line: &str) -> bool {
    line.contains("Segmentation fault")
        || line.contains("Traceback (most recent call last)")
        || line.contains("panicked at")
        || line.contains("FATAL ERROR")
}

/// Match the out-of-context screen (`context (window|length) (exceeded|is full)|Prompt is too long`).
fn is_out_of_context(line: &str) -> bool {
    let l = line.to_lowercase();
    if l.contains("prompt is too long") { return true; }
    (l.contains("context window") || l.contains("context length"))
        && (l.contains("exceeded") || l.contains("is full"))
}

fn error_screen(line: &str) -> Option<&'static str> {
    if is_api_error(line) {
        Some("api error")
    } else if is_login(line) {
        Some("login prompt")
    } else if is_conn(line) {
        Some("connection error")
    } else if is_crash(line) {
        Some("crash")
    } else if is_out_of_context(line) {
        Some("out of context")
    } else { None }
}

/// `(?:^|\s)[marks]\s*$`: the row ends in one of these marks, alone. `45%`, `</div>` and `C#` are words, no prompt.
fn ends_in_lone_mark(line: &str, marks: &[char]) -> bool {
    let row = line.trim_end();
    row.strip_suffix(marks).is_some_and(|before| before.is_empty() || before.ends_with(char::is_whitespace))
}

fn is_composer(line: &str) -> bool {
    // `(?:^|\s)[❯>]\s*$`
    if ends_in_lone_mark(line, &['❯', '>']) { return true; }
    // `│\s*>\s*│`
    if let Some(at) = line.find('│') {
        let rest = line[at + '│'.len_utf8()..].trim_start();
        if let Some(stripped) = rest.strip_prefix('>') {
            if stripped.trim_start().starts_with('│') { return true; }
        }
    }
    let l = line.to_lowercase();
    l.contains("⏵⏵")
        || l.contains("bypass permissions on")
        || l.contains("accept edits on")
        || l.contains("plan mode on")
}

fn is_busy(line: &str) -> bool {
    let l = line.to_lowercase();
    l.contains("esc to interrupt") || l.contains("· ") && l.contains(" tokens") || line.contains('⎿')
        || l.contains("running…")
        || l.contains("thinking…")
}

fn is_spinner(line: &str) -> bool {
    // `·\s*[↓↑]\s*[0-9][0-9.,]*[kKmM]?\s+tokens`
    if spinner_tokens(line) { return true; }
    // `[…(]\s*ELAPSED\b` or `(?<![\w.])ELAPSED\s+·`
    if spinner_elapsed_after_open(line) || spinner_elapsed_before_dot(line) { return true; }
    false
}

fn is_elapsed_char_at(bytes: &[u8], i: usize) -> bool { i < bytes.len() && (bytes[i] as char).is_ascii_digit() }

/// Match one `ELAPSED` (`[0-9]+h( [0-9]+m)?( [0-9]+s)?|[0-9]+m( [0-9]+s)?|[0-9]+s`) starting at `i`,
/// returning the index just past it, or `None`.
fn match_elapsed(bytes: &[u8], i: usize) -> Option<usize> {
    let mut j = i;
    while is_elapsed_char_at(bytes, j) { j += 1; }
    if j == i { return None; }
    let unit = *bytes.get(j)? as char;
    match unit {
        'h' => {
            j += 1;
            // optional ` <num>m`
            j = match_space_number_unit(bytes, j, 'm').unwrap_or(j);
            // optional ` <num>s`
            j = match_space_number_unit(bytes, j, 's').unwrap_or(j);
            Some(j)
        }
        'm' => {
            j += 1;
            j = match_space_number_unit(bytes, j, 's').unwrap_or(j);
            Some(j)
        }
        's' => Some(j + 1),
        _ => None,
    }
}

/// Match ` <digits><unit>` (one space, digits, then `unit`), returning the past-index.
fn match_space_number_unit(bytes: &[u8], i: usize, unit: char) -> Option<usize> {
    let mut j = i;
    while j < bytes.len() && (bytes[j] as char).is_whitespace() && (bytes[j] as char) != '\n' { j += 1; }
    if j == i { return None; }
    let start = j;
    while is_elapsed_char_at(bytes, j) { j += 1; }
    if j == start { return None; }
    if j < bytes.len() && (bytes[j] as char).to_ascii_lowercase() == unit {
        Some(j + 1)
    } else { None }
}

fn spinner_tokens(line: &str) -> bool {
    // ·\s*[↓↑]\s*[0-9][0-9.,]*[kKmM]?\s+tokens
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = line[i..].chars().next().unwrap();
        if c == '·' {
            let mut j = i + c.len_utf8();
            while j < bytes.len() && (bytes[j] as char).is_whitespace() { j += 1; }
            if j < bytes.len() && line[j..].starts_with(['↓', '↑']) {
                j += '↓'.len_utf8();
                while j < bytes.len() && (bytes[j] as char).is_whitespace() { j += 1; }
                if j < bytes.len() && (bytes[j] as char).is_ascii_digit() {
                    while j < bytes.len() && matches!(bytes[j] as char, '0'..='9' | '.' | ',') { j += 1; }
                    if j < bytes.len() && matches!(bytes[j] as char, 'k' | 'K' | 'm' | 'M') { j += 1; }
                    while j < bytes.len() && (bytes[j] as char).is_whitespace() { j += 1; }
                    if line[j..].starts_with("tokens") { return true; }
                }
            }
        }
        i += c.len_utf8();
    }
    false
}

fn spinner_elapsed_after_open(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = line[i..].chars().next().unwrap();
        if c == '…' || c == '(' {
            let mut j = i + c.len_utf8();
            while j < bytes.len() && (bytes[j] as char).is_whitespace() { j += 1; }
            if let Some(end) = match_elapsed(bytes, j) {
                // \b after: a word boundary — the next char is not a word char.
                if end >= bytes.len() || !is_word_byte(bytes[end] as char) { return true; }
            }
        }
        i += c.len_utf8();
    }
    false
}

fn spinner_elapsed_before_dot(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = match_elapsed(bytes, i) {
            // (?<![\w.]) before
            let before_ok = i == 0 || !is_word_byte(bytes[i - 1] as char) && bytes[i - 1] != b'.';
            // `ELAPSED\s+·`
            if before_ok {
                let mut j = end;
                while j < bytes.len() && (bytes[j] as char).is_whitespace() { j += 1; }
                if j > end && line[j..].starts_with('·') { return true; }
            }
            i = end.max(i + 1);
        } else { i += 1; }
    }
    false
}

fn is_word_byte(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' }

fn is_shell(line: &str) -> bool {
    let t = line.trim_end();
    if t.is_empty() { return false; }
    // `(?:^|\s)(?:\$|%|#)\s*$`
    if ends_in_lone_mark(t, &['$', '%', '#']) { return true; }
    // `[\w.@-]+@[\w.-]+:[^$#%]*[$#%]\s*$`
    let t2 = t.trim_end_matches(|c: char| c.is_whitespace());
    if let Some(last2) = t2.chars().last() {
        if matches!(last2, '$' | '#' | '%') {
            if let Some(at) = t2.find('@') {
                let before = &t2[..at];
                if !before.is_empty() && before.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-')) {
                    if let Some(colon) = t2[at..].find(':') {
                        let host = &t2[at + 1..at + colon];
                        if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')) {
                            let after = &t2[at + colon + 1..t2.len() - 1];
                            if !after.contains(['$', '#', '%']) { return true; }
                        }
                    }
                }
            }
        }
    }
    false
}

fn is_agent_selector(line: &str) -> bool {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix('←') {
        let rest = rest.trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let after = rest[digits.len()..].trim_start();
            if let Some(tail) = after.strip_prefix("agent") {
                if tail.starts_with('s') || tail.is_empty() || tail.chars().next().is_none_or(|c| !is_word_byte(c)) {
                    return true;
                }
            }
        }
    }
    if let Some(rest) = t.strip_prefix('●') {
        let rest = rest.trim_start();
        if let Some(tail) = rest.strip_prefix("main") {
            return tail.is_empty() || !tail.chars().next().is_some_and(is_word_byte);
        }
    }
    false
}

fn is_agent_entry(line: &str) -> bool {
    let t = line.trim_start();
    for bullet in ['●', '◯', '○'] {
        if let Some(rest) = t.strip_prefix(bullet) {
            let r = rest.trim_start();
            return !r.is_empty() && rest.len() != r.len();
        }
    }
    false
}

fn is_agent_more(line: &str) -> bool {
    let t = line.trim();
    let Some(rest) = t.strip_prefix('↓') else { return false };
    let rest = rest.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { return false; }
    let after = rest[digits.len()..].trim_start();
    after.trim_end() == "more"
}

fn pane_status(lines: &[&str], chrome: &PaneChrome) -> Option<String> {
    let chrome_tail = lines.last().is_some_and(|l| chrome.is_chrome(l));
    let mut selector = false;
    let mut saw_list = false;
    let mut errored = false;
    let mut found: Option<(usize, &str)> = None;
    for (at, line) in lines.iter().enumerate().rev() {
        if is_agent_selector(line) {
            selector = true;
            saw_list = true;
            continue;
        }
        let entry = is_agent_entry(line);
        let more = is_agent_more(line);
        if entry || more || chrome.is_chrome(line) {
            saw_list = saw_list || entry || more;
            errored = errored || error_screen(line).is_some();
            continue;
        }
        found = Some((at, line));
        break;
    }
    if let Some((at, line)) = found {
        if !errored && boxed_composer(line, lines.get(at + 1).copied()) {
            return None;
        }
        let composer = is_composer(line);
        return Some(if selector || (saw_list && !errored && composer) || chrome_tail {
            line.to_owned()
        } else {
            (*lines.last().unwrap()).to_owned()
        });
    }
    if saw_list {
        None
    } else { Some((*lines.last().unwrap()).to_owned()) }
}

fn is_overlay(tail: &str) -> bool {
    let l = tail.to_lowercase();
    l.contains("expanded subagent list") || l.contains("expanded builder list") || l.contains("subagent panel")
}

pub fn pane_mark(tail: &str, settings: &PaneSettings) -> Option<(String, String)> {
    let prompts = &settings.prompts;
    // A HELPER'S PAGE FIRST: its exact last line says what the pane is, whatever the chat it covers still shows above.
    if crate::cliprompt::has_helper_page_tail(tail, prompts) {
        if let Some(page) = crate::cliprompt::asking(tail, prompts).filter(|p| p.helper_page()) {
            return Some(("prompt".to_owned(), crate::cliprompt::blocked(tail, page, &serde_json::Map::new(), "")));
        }
    }
    if settings.agy_signin {
        if let Some(why) = agy_pane_login_refusal(tail) {
            return Some(("error".to_owned(), format!("{NEEDS_SIGNIN}: {why}")));
        }
    }
    if let Some(why) = pane_folder_gone(tail) {
        return Some(("error".to_owned(), why));
    }
    let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    // AT ITS EMPTY PROMPT: the turn reader's own reader decides first, so no bar under the box is ever the row found.
    if lines.is_empty() || crate::cliprompt::at_idle_prompt(tail, &settings.idle, &settings.chrome).is_some() { return None; }
    let last = pane_status(&lines, &settings.chrome)?;
    let collapsed = last.split_whitespace().collect::<Vec<_>>().join(" ");
    let head: String = collapsed.chars().take(120).collect();
    if let Some(name) = error_screen(&last) {
        return Some(("error".to_owned(), format!("its pane shows {name}: {head}")));
    }
    if is_composer(&last) { return None; }
    if is_spinner(&last) {
        return Some(("busy".to_owned(), format!("{SPINNER_SAYS}{head}")));
    }
    if is_busy(&last) { return None; }
    if is_shell(&last) {
        return Some((
            "error".to_owned(),
            format!("its pane shows a shell prompt, so the CLI is gone: {head}"),
        ));
    }
    if is_overlay(tail) { return None; }
    // THE QUESTION LAST: a composer, a spinner, a busy line or a shell underneath is the pane's truer state — the
    // question in the window is then a remnant of one already answered or dead, still inside the scrollback window —
    // so only a pane that is none of those reads blocked at the question it still shows.
    if let Some(prompt) = crate::cliprompt::asking(tail, prompts) {
        // No record is read here, so a seat's own sign-in page is not named: the seat list and the start do (crate::gather
        // `blocked_at`, crate::duty::start), and they read the record.
        return Some(("prompt".to_owned(), crate::cliprompt::blocked(tail, prompt, &serde_json::Map::new(), "")));
    }
    // THE TOP OF THE BOX AND NOTHING UNDER IT: the deciding row is a rule with the session's name in it, so the input
    // box is there and its prompt was not yet drawn when the look was taken. That look says nothing: it begins a
    // stretch as a still pane does, so a CLI that dies with its box half drawn is told once the stretch has stood.
    if rules_off(&last) && !is_box_edge(&last) {
        return Some((UNDRAWN.to_owned(), format!("its pane ends at the top of its input box, the prompt not yet drawn under it: {head}")));
    }
    // TOO NARROW TO READ: only the missing prompt depends on rows a narrow screen cuts or wraps, so a screen under
    // `seats.orca_pane_min_cols` (its width read off the screen, fleetd_bones `screen_cols`) says nothing of it.
    if let Some(cols) = fleetd_bones::seat_passes::screen_cols(tail).filter(|cols| *cols < settings.min_cols) {
        return Some((NARROW.to_owned(), format!("its pane is {cols} columns wide, under min {} cols: too narrow to read whether it shows a prompt ({head})", settings.min_cols)));
    }
    Some(("frozen".to_owned(), format!("its pane shows no prompt: {head}")))
}

/// The [`pane_mark`] kind of a screen too narrow to read: the pane sensor reads it UNKNOWN, never broken.
pub const NARROW: &str = "narrow";

/// The [`pane_mark`] kind of a screen caught before its input box was drawn whole: told only when it stands a whole stretch.
pub const UNDRAWN: &str = "undrawn";

/// Whether one look of a [`pane_mark`] kind says nothing of the seat.
pub fn no_verdict(kind: &str) -> bool { kind == NARROW || kind == UNDRAWN }

pub use fleetd_bones::seat_passes::spinner_stale;
use fleetd_bones::seat_passes::{boxed_composer, is_box_edge, rules_off, PaneChrome};


pub const ROWS_PER_SEAT: usize = 512;

pub const LEDGER_VERSION: i64 = 1;

/// The words a reading begins with when the vendor says the account's prepaid balance is gone ([`credit_empty`]); the
/// Agents page names the fault by them (`pages_people_trace.rs` `faults_of`).
pub const CREDIT_EMPTY: &str = "its credit is empty";
const CREDIT_CLASS: &str = "credit_balance_exhausted";

/// Whether an error answer says the account's prepaid balance is gone, by the vendor's code or its sentence. The gateway
/// passes it on as a 502, so the status says nothing.
pub fn credit_empty(answer: &str) -> bool {
    let text = answer.trim();
    let body = api_status(text).and_then(|status| text.split_once(&status)).map_or(text, |(_, rest)| rest.trim_start_matches([' ', ':']));
    // OpenAI's sentence, and Anthropic's, which comes as a plain `invalid_request_error` with no code of its own.
    let sentence = |s: &str| s == "You have no credits remaining" || s.starts_with("You have no credits remaining.")
        || s.starts_with("Your credit balance is too low to access the Anthropic API");
    // An explicit error code wins over the prose, which can quote another error.
    if body.starts_with('{') {
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(body) else { return false };
        let error = doc.get("error").unwrap_or(&doc);
        return match error.get("code").and_then(|v| v.as_str()) {
            Some(code) => code == CREDIT_CLASS,
            None => error.get("message").and_then(|v| v.as_str()).is_some_and(sentence),
        };
    }
    body == CREDIT_CLASS || sentence(body)
}

pub const CLASSES: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "request_too_large",
    "rate_limit_error",
    "api_error",
    "overloaded_error",
];

/// How long a cancelled request with no token must have been open to read as a [`HOLD_CLASS`]: measured, a ~513k-token
/// cached request answers its first token in 2-5 s and Claude Code cancels a request with no headers at 339-360 s, so
/// two minutes is no prefill and still well before the cancel.
pub const PROVIDER_HOLD_MS: f64 = 120_000.0;

/// The proxy's first-content stall (CLIProxyAPI `UpstreamStallError`, phase `first-content`), said in its 504 body.
const FIRST_CONTENT_STALL: &str = "stalled in first-content";

/// Whether a failed row is a request the provider held (see [`HOLD_CLASS`]).
pub fn provider_hold(row: &Row) -> bool {
    let fail = row_fail(row);
    let status = fail.and_then(|f| f.get("status_code")).and_then(|s| s.as_i64());
    let body = fail.and_then(|f| f.get("body")).and_then(|b| b.as_str()).unwrap_or("");
    match status {
        Some(504) => body.contains(FIRST_CONTENT_STALL),
        Some(499) => {
            let open = row.get("latency_ms").and_then(as_f64_nonbool).unwrap_or(0.0);
            let out = row.get("tokens").and_then(|t| t.get("output_tokens")).and_then(|t| t.as_i64()).unwrap_or(0);
            open >= PROVIDER_HOLD_MS && out <= 0
        }
        _ => false,
    }
}

/// The provider's own words on a rate-limit or overload answer: the error message of its JSON body, else the body,
/// ids taken out and bounded, so a page can quote what the vendor said.
pub fn provider_words(row: &Row) -> Option<String> {
    let body = row_fail(row).and_then(|f| f.get("body")).and_then(|b| b.as_str())?.trim();
    if body.is_empty() { return None; }
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let message = parsed.as_ref().and_then(|v| {
        v.get("error").and_then(|e| e.get("message")).or_else(|| v.get("message")).and_then(|m| m.as_str()).map(str::to_owned)
    });
    let said = strip_ids(message.as_deref().unwrap_or(body));
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    if said.is_empty() { return None; }
    Some(if said.chars().count() > 200 { format!("{}...", said.chars().take(200).collect::<String>()) } else { said })
}

fn fold_text(text: &str) -> bool {
    let l = text.to_lowercase();
    contains_any(&l, &["prompt is too long"])
        || (l.contains("context ") && (l.contains("window") || l.contains("length")))
        || l.contains("too many tokens")
        || l.contains("request_too_large")
        || l.contains("request over the")
        || l.contains("per-request cap")
        || l.contains("maximum context")
}

fn context_text(text: &str) -> bool {
    let l = text.to_lowercase();
    l.contains("prompt is too long")
        || l.contains("context window")
        || l.contains("context length")
        || l.contains("context_window")
        || l.contains("context_length")
        || l.contains("too many tokens")
        || l.contains("maximum context")
}

fn rate_text(text: &str) -> bool {
    let l = text.to_lowercase();
    has_429(&l)
        || (l.contains("rate") && (l.contains("limit") || l.contains("_limit") || l.contains("rate limit")))
        || contains_word(&l, "rate")
        || l.contains("usage limit")
        || l.contains("too many requests")
        || l.contains("overloaded")
        || has_529(&l)
        || l.contains(" 529")
        || l.contains("529 ")
        || l.starts_with("529")
}

/// `\b429\b` loosely: a standalone 429 token.
fn has_429(lower: &str) -> bool { contains_word(lower, "429") }

/// `\b529\b` loosely.
fn has_529(lower: &str) -> bool { contains_word(lower, "529") }

fn transient_text(text: &str) -> bool {
    let l = text.to_lowercase();
    l.contains("request timed out")
        || l.contains("no data arrived")
        || l.contains("server error")
        || (l.contains("stream ") && (l.contains("idle") || l.contains("error") || l.contains("disconnected") || l.contains("closed")))
        || l.contains("stream error")
        || l.contains("stream idle")
        || l.contains("stream disconnected")
        || l.contains("stream closed")
        || (l.contains("connection ") && (l.contains("error") || l.contains("reset") || l.contains("refused")))
        || l.contains("connection error")
        || l.contains("connection reset")
        || l.contains("connection refused")
        || l.contains("econnreset")
        || l.contains("econnrefused")
        || l.contains("socket hang up")
        || ["500", "502", "503", "504"].iter().any(|code| contains_word(&l, code))
        || l.contains("terminated")
}

fn contains_word(hay: &str, word: &str) -> bool {
    let bytes = hay.as_bytes();
    let mut i = 0;
    while let Some(pos) = hay[i..].find(word) {
        let at = i + pos;
        let before_ok = at == 0 || !is_word_byte(bytes[at - 1] as char);
        let end = at + word.len();
        let after_ok = end >= bytes.len() || !is_word_byte(bytes[end] as char);
        if before_ok && after_ok { return true; }
        i = at + word.len();
    }
    false
}

fn contains_any(hay: &str, needles: &[&str]) -> bool { needles.iter().any(|n| hay.contains(n)) }

fn known_class(word: &str) -> Option<&'static str> { CLASSES.iter().copied().find(|c| *c == word) }

pub fn error_class(body: Option<&str>) -> String {
    let body = body.unwrap_or("");
    if let Some(code) = refusal_code(body) {
        return format!("content refusal ({code})");
    }
    if credit_empty(body) { return CREDIT_CLASS.to_owned(); }
    match json_class_opt(body) {
        JsonClass::Parsed(class) => class.to_owned(),
        JsonClass::ParsedUnknown => {
            if context_text(body) {
                "request_too_large".to_owned()
            } else { "unparsed".to_owned() }
        }
        JsonClass::Unparsed => {
            if context_text(body) {
                "request_too_large".to_owned()
            } else { "unparsed".to_owned() }
        }
    }
}

enum JsonClass {
    Parsed(&'static str),
    ParsedUnknown,
    Unparsed,
}

fn json_class_opt(body: &str) -> JsonClass {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => {
            if let Some(obj) = value.as_object() {
                if let Some(err) = obj.get("error").and_then(|e| e.as_object()) {
                    if let Some(t) = err.get("type").and_then(|t| t.as_str()) {
                        if let Some(known) = known_class(t) { return JsonClass::Parsed(known); }
                    }
                }
                if let Some(t) = obj.get("type").and_then(|t| t.as_str()) {
                    if let Some(known) = known_class(t) { return JsonClass::Parsed(known); }
                }
            }
            JsonClass::ParsedUnknown
        }
        Err(_) => JsonClass::Unparsed,
    }
}

/// One ledger row, as the api sensor reads it (a tolerant view over `serde_json::Value`).
pub type Row = serde_json::Value;

fn row_fail(row: &Row) -> Option<&serde_json::Map<String, serde_json::Value>> { row.get("fail").and_then(|f| f.as_object()) }

fn strip_ids(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // `(?:request_id|trace_id|id)["':= ]+[A-Za-z0-9_.:-]+`
        if let Some(consumed) = match_id_field(&chars, i) {
            out.push_str("<id>");
            i += consumed;
            continue;
        }
        // `\b[0-9a-f]{8}-[0-9a-f-]{27,}\b`
        if let Some(consumed) = match_uuid(&chars, i) {
            out.push_str("<id>");
            i += consumed;
            continue;
        }
        // `\bgw-[0-9a-f-]+\b`
        if let Some(consumed) = match_gw(&chars, i) {
            out.push_str("<id>");
            i += consumed;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_id_char(c: char) -> bool { c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') }

const SEP: &str = "\"' := "; // quote, apostrophe, space, colon, equals

fn match_id_field(chars: &[char], i: usize) -> Option<usize> {
    for key in ["request_id", "trace_id", "id"] {
        let klen = key.chars().count();
        if i + klen <= chars.len() && chars[i..i + klen].iter().copied().eq(key.chars()) {
            // word boundary before
            if i > 0 && is_word_byte(chars[i - 1]) && key == "id" {
            }
            let mut j = i + klen;
            let mut saw_sep = false;
            while j < chars.len() && SEP.contains(chars[j]) {
                saw_sep = true;
                j += 1;
            }
            if !saw_sep { return None; }
            let start = j;
            while j < chars.len() && is_id_char(chars[j]) { j += 1; }
            if j > start { return Some(j - i); }
        }
    }
    None
}

fn match_uuid(chars: &[char], i: usize) -> Option<usize> {
    if i > 0 && is_word_byte(chars[i - 1]) { return None; }
    let mut j = i;
    for _ in 0..8 {
        if j >= chars.len() || !chars[j].is_ascii_hexdigit() { return None; }
        j += 1;
    }
    if j >= chars.len() || chars[j] != '-' { return None; }
    j += 1;
    let start = j;
    let mut count = 0;
    while j < chars.len() && (chars[j].is_ascii_hexdigit() || chars[j] == '-') {
        j += 1;
        count += 1;
    }
    if count < 27 { return None; }
    let _ = start;
    if j < chars.len() && is_word_byte(chars[j]) { return None; }
    Some(j - i)
}

fn match_gw(chars: &[char], i: usize) -> Option<usize> {
    if i > 0 && is_word_byte(chars[i - 1]) { return None; }
    if i + 3 > chars.len() || chars[i] != 'g' || chars[i + 1] != 'w' || chars[i + 2] != '-' { return None; }
    let mut j = i + 3;
    let start = j;
    while j < chars.len() && (chars[j].is_ascii_hexdigit() || chars[j] == '-') { j += 1; }
    if j == start { return None; }
    if j < chars.len() && is_word_byte(chars[j]) { return None; }
    Some(j - i)
}

pub fn header(row: &Row, name: &str) -> Option<String> {
    let headers = row.get("response_headers").and_then(|h| h.as_object())?;
    for (key, value) in headers {
        if key.to_lowercase() == name.to_lowercase() {
            return Some(match value {
                serde_json::Value::Array(a) => a.first().and_then(json_to_string).unwrap_or_default(),
                other => json_to_string(other).unwrap_or_default(),
            });
        }
    }
    None
}

fn json_to_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn oversize(row: &Row) -> bool {
    if !row.get("failed").and_then(|f| f.as_bool()).unwrap_or(false) { return false; }
    let body = row_fail(row).and_then(|f| f.get("body")).and_then(|b| b.as_str());
    let header = header(row, GATE_HEADER);
    terminal(body.unwrap_or(""), header.as_deref()).is_some()
}

pub fn held(row: &Row) -> bool {
    if !row.get("failed").and_then(|f| f.as_bool()).unwrap_or(false) || oversize(row) { return false; }
    let body = row_fail(row).and_then(|f| f.get("body")).and_then(|b| b.as_str());
    if gate(body.unwrap_or("")).is_some() { return true; }
    match row.get("response_headers").and_then(|h| h.as_object()) {
        Some(headers) => headers.keys().any(|k| k.to_lowercase() == GATE_HEADER.to_lowercase()),
        None => false,
    }
}

pub fn gate_label(row: &Row) -> Option<String> {
    if !held(row) { return None; }
    let body = row_fail(row).and_then(|f| f.get("body")).and_then(|b| b.as_str());
    if let Some(label) = gate(body.unwrap_or("")) {
        if label != "keygate" { return Some(label.chars().take(80).collect()); }
    }
    if let Some(headers) = row.get("response_headers").and_then(|h| h.as_object()) {
        for (key, value) in headers {
            if key.to_lowercase() == GATE_HEADER.to_lowercase() {
                let got = match value {
                    serde_json::Value::Array(a) => a.first().and_then(json_to_string),
                    other => json_to_string(other),
                };
                return Some(match got {
                    Some(v) if !v.is_empty() => format!("keygate: {}", v.chars().take(60).collect::<String>()),
                    _ => "keygate".to_owned(),
                });
            }
        }
    }
    Some("keygate".to_owned())
}

pub fn request_size(row: &Row) -> Option<i64> {
    let mut got = row
        .get("token_breakdown")
        .and_then(|t| t.get("input"))
        .and_then(|t| t.get("total_tokens"))
        .and_then(|t| t.as_i64());
    if got.is_none_or(|n| n <= 0) { got = row.get("tokens").and_then(|t| t.get("input_tokens")).and_then(|t| t.as_i64()); }
    got.filter(|n| *n > 0)
}

pub fn usage_limit(row: &Row) -> bool {
    let fail = row_fail(row);
    if fail.and_then(|f| f.get("status_code")).and_then(|s| s.as_i64()) == Some(429) {
        return true;
    }
    fail.and_then(|f| f.get("body"))
        .and_then(|b| b.as_str())
        .is_some_and(|b| {
            let l = b.to_lowercase();
            l.contains("usage limit") || l.contains("usage_limit") || l.contains("usagelimit")
        })
}

pub fn error_sign(row: &Row) -> Option<String> {
    let fail = row_fail(row);
    let status = fail.and_then(|f| f.get("status_code")).and_then(|s| s.as_i64());
    let body = fail.and_then(|f| f.get("body")).and_then(|b| b.as_str());
    if status.is_none() && body.is_none_or(|b| b.is_empty()) { return None; }
    if oversize(row) {
        let status_word = valid_status(status);
        let digest = &fleetd_infra::crypto::sha256_hex(b"oversize")[..16];
        return Some(format!("{status_word} {OVERSIZE_CLASS} #{digest}"));
    }
    let status_word = valid_status(status);
    if provider_hold(row) {
        let digest = &fleetd_infra::crypto::sha256_hex(HOLD_CLASS.as_bytes())[..16];
        return Some(format!("{status_word} {HOLD_CLASS} #{digest}"));
    }
    let stripped = strip_ids(body.unwrap_or(""));
    let digest = &fleetd_infra::crypto::sha256_hex(stripped.as_bytes())[..16];
    Some(format!("{status_word} {} #{digest}", error_class(body)))
}

fn valid_status(status: Option<i64>) -> String {
    match status {
        Some(s) if (100..=599).contains(&s) => s.to_string(),
        _ => "unknown-status".to_owned(),
    }
}

/// Whether a sign is a [`HOLD_CLASS`] (a request the provider held open with no token).
pub fn is_provider_hold(sign: Option<&str>) -> bool {
    sign.and_then(|s| s.split(" #").next()).is_some_and(|head| head.split_once(' ').is_some_and(|(_, cls)| cls == HOLD_CLASS))
}

pub fn sign_remedy(sign: Option<&str>) -> Option<&'static str> {
    let sign = sign?;
    if sign.is_empty() { return None; }
    if oversize_of(sign) || refusal_of(sign).is_some() { return Some("fold"); }
    let head = sign.split(" #").next().unwrap_or("");
    let mut parts = head.splitn(2, ' ');
    let status = parts.next().unwrap_or("");
    let cls = parts.next().unwrap_or("");
    if status == "413" || cls == "request_too_large" { return Some("fold"); }
    if status == "400" && cls == "invalid_request_error" { return Some("fold"); }
    if is_upstream_overload(sign) { return Some("wait"); }
    None
}

pub fn sign_remedies(sign: Option<&str>) -> Vec<&'static str> {
    match sign_remedy(sign) {
        Some("fold") if sign.and_then(refusal_of).is_some() => vec!["fold", "reroute"],
        Some(word) => vec![word],
        None => Vec::new(),
    }
}

fn api_status(text: &str) -> Option<String> {
    let t = text.trim_start();
    let after = if let Some(rest) = t.strip_prefix("API Error:") {
        let rest = rest.trim_start();
        rest.strip_prefix("HTTP").map(|r| r.trim_start()).unwrap_or(rest)
    } else {
        let rest = t.strip_prefix("HTTP")?;
        rest.trim_start()
    };
    if after.len() >= 3 && after.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
        let next_ok = after.len() == 3 || !is_word_byte(after.as_bytes()[3] as char);
        if next_ok { return Some(after[..3].to_owned()); }
    }
    None
}

const NO_RETRY: &[&str] = &[
    "authentication_failed",
    "authentication_error",
    "unauthenticated",
    "vendor_unauthenticated",
    "permission_error",
    "permission_denied",
    "login_required",
    "not_found_error",
];

fn auth_text(text: &str) -> bool {
    let l = text.to_lowercase();
    contains_word(&l, "unauthenticated")
        || l.contains("authentication error")
        || l.contains("authentication_error")
        || l.contains("authentication failed")
        || l.contains("authentication_failed")
        || l.contains("permission error")
        || l.contains("permission_error")
        || l.contains("permission denied")
        || l.contains("permission_denied")
        || l.contains("login required")
        || l.contains("login_required")
}

fn untyped_permanent_or_500(text: &str) -> bool { ["401", "403", "404", "500"].iter().any(|n| contains_word(text, n)) }

/// The AGY native failure labels (`hosts.AGY_FAILURE_LABELS`).
const AGY_FAILURE_LABELS: &[(&str, &str)] = &[
    ("vendor_not_found", "NOT_FOUND (HTTP 404)"),
    ("vendor_resource_exhausted", "RESOURCE_EXHAUSTED (HTTP 429)"),
    ("vendor_internal", "INTERNAL (HTTP 500)"),
    ("vendor_unavailable", "UNAVAILABLE (HTTP 503)"),
];

fn agy_label(error: &str) -> Option<&'static str> { AGY_FAILURE_LABELS.iter().find(|(k, _)| *k == error).map(|(_, v)| *v) }

pub fn turn_remedy(text: &str) -> (&'static str, Option<&'static str>) {
    if fold_text(text) { return ("too large", Some("fold")); }
    if rate_text(text) { return ("rate limit", Some("continue")); }
    if transient_text(text) { return ("stream", Some("continue")); }
    ("unclassed", None)
}

pub fn ending_remedy(ending: &serde_json::Value) -> (String, Option<&'static str>, bool) {
    let error = ending.get("error").and_then(|e| e.as_str()).unwrap_or("");
    let text = ending.get("text").and_then(|t| t.as_str()).unwrap_or("");
    let code = api_status(text);
    if credit_empty(text) { return ("credit empty".to_owned(), None, false); }
    if NO_RETRY.contains(&error)
        || matches!(code.as_deref(), Some("401") | Some("403") | Some("404"))
        || auth_text(text)
    {
        return ("unclassed".to_owned(), None, false);
    }
    if code.as_deref() == Some("500") {
        return if error == "server_error" {
            ("stream".to_owned(), Some("continue"), false)
        } else {
            ("unclassed".to_owned(), None, false)
        };
    }
    if let Some(label) = agy_label(error) {
        return (format!("provider {label}"), Some("continue"), true);
    }
    if error == "rate_limit" || code.as_deref() == Some("429") { return ("rate limit".to_owned(), Some("continue"), true); }
    if untyped_permanent_or_500(text) { return ("unclassed".to_owned(), None, false); }
    let (kind, remedy) = turn_remedy(text);
    (kind.to_owned(), remedy, false)
}


#[derive(Debug, Clone, PartialEq)]
pub struct ApiRow {
    pub at: f64,
    pub failed: bool,
    pub sign: Option<String>,
    pub size: Option<i64>,
    pub session: Option<String>,
    pub held: bool,
    pub usage_limit: bool,
    /// The credential label the request drew on (the row's `source`), when it names one: "another account of the
    /// pool" is judged against the accounts the run's failures used.
    pub account: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ApiState {
    pub window_s: f64,
    pub seats: std::collections::BTreeMap<String, Vec<ApiRow>>,
    pub newest: f64,
    pub retry: std::collections::BTreeMap<String, f64>,
    pub retry_s: std::collections::BTreeMap<String, i64>,
    pub provider: std::collections::BTreeMap<String, String>,
    /// The newest rate-limit or overload answer's own words per seat, with the row's `at` ([`provider_words`]).
    pub said: std::collections::BTreeMap<String, (f64, String)>,
}

fn row_when(row: &Row) -> f64 {
    let at = row.get("at").and_then(as_f64_nonbool);
    at.or_else(|| row.get("ts").and_then(as_f64_nonbool)).unwrap_or(0.0)
}

fn as_f64_nonbool(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

impl ApiState {
    pub fn new(window_s: f64) -> Self {
        ApiState { window_s, ..Default::default() }
    }

    pub fn add(&mut self, row: &Row) {
        let kind = row.get("kind").and_then(|k| k.as_str());
        if kind != Some("request") || !fleetd_infra::json::py_eq_int(row.get("v"), LEDGER_VERSION) { return; }
        let at = row_when(row);
        if !(at.is_finite()) || at <= 0.0 { return; }
        let seat = row.get("seat").and_then(|s| s.as_str()).unwrap_or("").to_owned();
        if seat.is_empty() { return; }
        if let Some(prov) = row.get("provider").and_then(|p| p.as_str()) {
            if !prov.trim().is_empty() { self.provider.insert(seat.clone(), prov.trim().to_owned()); }
        }
        let gated = held(row);
        let failed = row.get("failed").and_then(|f| f.as_bool()).unwrap_or(false) && !gated;
        let session = row.get("session_id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_owned());
        if failed {
            let status = row_fail(row).and_then(|f| f.get("status_code")).and_then(|s| s.as_i64());
            if matches!(status, Some(429) | Some(529) | Some(503)) {
                let after = header(row, "Retry-After");
                let secs = after.as_deref().and_then(|a| {
                    let t = a.trim();
                    if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                        t.parse::<i64>().ok()
                    } else { None }
                });
                if let Some(s) = secs.filter(|s| *s >= 0) {
                    self.retry.insert(seat.clone(), at + s as f64);
                    self.retry_s.insert(seat.clone(), s);
                }
            }
        }
        let sign = if failed {
            error_sign(row)
        } else if gated {
            gate_label(row)
        } else {
            None
        };
        let size = if failed || gated { None } else { request_size(row) };
        if failed && sign.as_deref().is_some_and(is_upstream_overload) && !is_provider_hold(sign.as_deref()) {
            if let Some(words) = provider_words(row) {
                if self.said.get(&seat).is_none_or(|(when, _)| *when <= at) { self.said.insert(seat.clone(), (at, words)); }
            }
        }
        let rows = self.seats.entry(seat).or_default();
        rows.push(ApiRow {
            at,
            failed,
            sign,
            size,
            session,
            held: gated,
            usage_limit: failed && usage_limit(row),
            account: row.get("source").and_then(|s| s.as_str()).filter(|s| !s.is_empty()).map(str::to_owned),
        });
        if rows.len() > ROWS_PER_SEAT {
            let drop = rows.len() - ROWS_PER_SEAT;
            rows.drain(0..drop);
        }
        if at > self.newest { self.newest = at; }
    }

    pub fn prune(&mut self, floor: f64) {
        let mut remove = Vec::new();
        for (seat, rows) in self.seats.iter_mut() {
            rows.retain(|r| r.at >= floor);
            if rows.is_empty() { remove.push(seat.clone()); }
        }
        for seat in remove { self.seats.remove(&seat); }
        let ex: Vec<String> = self.retry.iter().filter(|(_, until)| **until < floor).map(|(s, _)| s.clone()).collect();
        for s in ex {
            self.retry.remove(&s);
            self.retry_s.remove(&s);
        }
        self.said.retain(|_, (at, _)| *at >= floor);
    }

    pub fn run(&self, seat: &str, floor: f64, main: Option<&str>) -> ApiRun {
        let rows: Vec<&ApiRow> = self
            .seats
            .get(seat)
            .map(|r| r.iter().filter(|r| r.at >= floor && main.is_none_or(|m| r.session.as_deref() == Some(m))).collect())
            .unwrap_or_default();
        let mut run = 0usize;
        let mut tried: Vec<f64> = Vec::new();
        let mut signs: std::collections::BTreeSet<Option<String>> = Default::default();
        let mut sessions: std::collections::BTreeSet<Option<String>> = Default::default();
        let mut gates: std::collections::BTreeSet<String> = Default::default();
        let mut gated = 0i64;
        let mut last_ok = None;
        let mut last_ok_size = None;
        let mut last_ok_session = None;
        let mut usage_limited = true;
        let mut accounts: std::collections::BTreeSet<String> = Default::default();
        for row in rows.iter().rev() {
            if row.held {
                gated += 1;
                tried.push(row.at);
                if let Some(sign) = &row.sign { gates.insert(sign.clone()); }
                continue;
            }
            if !row.failed {
                last_ok = Some(row.at);
                last_ok_size = row.size;
                last_ok_session = row.session.clone();
                break;
            }
            run += 1;
            tried.push(row.at);
            signs.insert(row.sign.clone());
            sessions.insert(row.session.clone());
            usage_limited &= row.usage_limit;
            if let Some(account) = &row.account { accounts.insert(account.clone()); }
        }
        let sign = if signs.len() == 1 { signs.into_iter().next().flatten() } else { None };
        let source = if sessions.len() == 1 { sessions.into_iter().next().flatten() } else { None };
        let source_session = source.filter(|s| !s.trim().is_empty());
        ApiRun {
            count: run,
            since: tried.iter().cloned().fold(None, |a: Option<f64>, b| Some(a.map_or(b, |x| x.min(b)))),
            sign,
            held: gated,
            gates: gates.into_iter().collect(),
            trying_since: tried.iter().cloned().fold(None, |a: Option<f64>, b| Some(a.map_or(b, |x| x.min(b)))),
            trying_last: tried.iter().cloned().fold(None, |a: Option<f64>, b| Some(a.map_or(b, |x| x.max(b)))),
            source_session,
            last_ok,
            last_ok_size,
            last_ok_session,
            usage_limited: run > 0 && usage_limited,
            accounts,
        }
    }

    fn refusal_count_in_window(&self, seat: &str, now: f64, main: Option<&str>, span_s: f64) -> (i64, Option<f64>) {
        let floor = now - span_s;
        let mut count = 0i64;
        let mut last = f64::NEG_INFINITY;
        let mut newest = f64::NEG_INFINITY;
        if let Some(rows) = self.seats.get(seat) {
            for r in rows {
                let in_session = r.at >= floor && main.is_none_or(|m| r.session.as_deref() == Some(m));
                // A request that went through ENDS the burst: the seat was refused, got its answer, and was
                // refused again. Only retries of one turn (nothing between) collapse into one refusal.
                if in_session && !r.failed {
                    last = f64::NEG_INFINITY;
                    continue;
                }
                let kept = in_session && !r.held && r.sign.as_deref().is_some_and(|s| refusal_of(s).is_some());
                if !kept {
                    continue;
                }
                newest = r.at;
                if r.at - last >= REFUSAL_REPEAT_S {
                    count += 1;
                }
                last = r.at;
            }
        }
        (count, (newest.is_finite()).then_some(newest))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ApiRun {
    pub count: usize,
    pub since: Option<f64>,
    pub sign: Option<String>,
    pub held: i64,
    pub gates: Vec<String>,
    pub trying_since: Option<f64>,
    pub trying_last: Option<f64>,
    pub source_session: Option<String>,
    pub last_ok: Option<f64>,
    pub last_ok_size: Option<i64>,
    pub last_ok_session: Option<String>,
    pub usage_limited: bool,
    /// The credential labels the run's failed requests drew on (each row's `source`), for "another account of
    /// the pool".
    pub accounts: std::collections::BTreeSet<String>,
}


#[derive(Debug, Clone)]
pub struct ApiSettings {
    pub api_errors: i64,
    pub api_no_success_s: f64,
    pub overload_broken_after_s: f64,
    pub errored_min: f64,
    pub transient_resume_after_s: f64,
    /// `bones.seathealth.dated_wait_grace_s`: seconds past a wait the error dates before its continue is eligible.
    pub dated_wait_grace_s: f64,
    /// `seats.vendor_reset_zone`: the `<provider>=<IANA zone>` words a bare `resets at` stamp is read in.
    pub vendor_reset_zone: Vec<String>,
}

/// Consecutive API errors before the seat-health api sensor fires.
const API_ERRORS_BAR: i64 = 3;
/// Seconds a seat may keep sending with no request going through before its api sensor fires.
const API_NO_SUCCESS_S: f64 = 600.0;
const REFUSAL_BROKEN_AFTER_S: f64 = 180.0;
const REFUSAL_BROKEN_COUNT: i64 = 3;
const REFUSAL_REPEAT_S: f64 = 300.0;
const REFUSAL_BROKEN_WINDOW_S: f64 = 3600.0;

impl ApiSettings {
    /// The settings as `get` answers each key; a key it does not answer keeps the shipped default.
    pub fn read(get: impl Fn(&str) -> Option<serde_json::Value>) -> ApiSettings {
        let d = ApiSettings::default();
        ApiSettings {
            api_errors: API_ERRORS_BAR,
            api_no_success_s: API_NO_SUCCESS_S,
            overload_broken_after_s: d.overload_broken_after_s,
            errored_min: d.errored_min,
            transient_resume_after_s: d.transient_resume_after_s,
            dated_wait_grace_s: d.dated_wait_grace_s,
            vendor_reset_zone: get("seats.vendor_reset_zone")
                .and_then(|v| v.as_array().map(|ws| ws.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect()))
                .unwrap_or(d.vendor_reset_zone),
        }
    }
}

impl Default for ApiSettings {
    fn default() -> Self {
        ApiSettings {
            api_errors: 3,
            api_no_success_s: 600.0,
            overload_broken_after_s: 180.0,
            errored_min: 5.0,
            transient_resume_after_s: 300.0,
            dated_wait_grace_s: 60.0,
            vendor_reset_zone: crate::duty::shipped_defaults().get("seats.vendor_reset_zone").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect(),
        }
    }
}

/// The full api reading (`_ledger_reading` then `_turn_reading`).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiReading {
    /// The reading itself, three-way.
    pub reading: Reading,
    pub text: String,
    pub remedy: Option<String>,
    pub remedies: Vec<String>,
    /// The instant a rate-limit wall resets (when the remedy waits on one).
    pub wait_until: Option<f64>,
    /// The raw `Retry-After` behind a wait, when known.
    pub retry_after_s: Option<i64>,
    /// The provider the run names.
    pub provider: Option<String>,
    /// The provider the seat's own record names, whether or not a request failed in the window: the zone a refusal's bare
    /// reset is read in ([`turn_reading`]).
    pub vendor: Option<String>,
    /// The run's error sign (cause), when one error.
    pub cause: Option<String>,
    /// The content-refusal code the run's sign carries, when it is a refusal (`refusal_of`), else None.
    pub refusal: Option<String>,
    pub since: Option<f64>,
    /// The count/bar the run was judged against (for the doctor and the page).
    pub count: usize,
    pub bar: i64,
    pub held: i64,
    pub gates: Vec<String>,
    pub trying_last: Option<f64>,
    pub last_ok: Option<f64>,
    pub last_ok_size: Option<i64>,
    pub source_session: Option<String>,
    /// The checkpoint fallback this pass used, if any (`checkpoint`).
    pub checkpoint: Option<String>,
    pub usage_limited: bool,
    pub accounts: std::collections::BTreeSet<String>,
}

impl ApiReading {
    /// An unread api sensor: `why` is both the reading and its words, nothing counted.
    fn unknown(why: String) -> Self {
        ApiReading { reading: Reading::Unknown(why.clone()), text: why, ..ApiReading::healthy(0, ApiRun::default()) }
    }

    fn healthy(count: usize, run: ApiRun) -> Self {
        ApiReading {
            reading: Reading::Healthy,
            text: "no requests in the window".to_owned(),
            remedy: None,
            remedies: Vec::new(),
            wait_until: None,
            retry_after_s: None,
            provider: None,
            vendor: None,
            cause: None,
            refusal: None,
            since: run.since,
            count,
            bar: 0,
            held: run.held,
            gates: run.gates,
            trying_last: run.trying_last,
            last_ok: run.last_ok,
            last_ok_size: run.last_ok_size,
            source_session: run.source_session,
            checkpoint: None,
            usage_limited: false,
            accounts: Default::default(),
        }
    }
}

/// `state`/`why` are the fold's result; `main` is the seat's own main session binding (or `None` for
/// unbound, `Some(None)` for bound-but-unnamed); `retry`/`retry_s` are the ApiState's dicts; `posted`
/// is a `posted(seat, since)` answer already evaluated for the overload heal.
pub struct LedgerInput<'a> {
    pub state: &'a ApiState,
    pub why: Option<String>,
    pub main: MainBinding,
    pub settings: &'a ApiSettings,
    pub provider_from_record: Option<String>,
    /// The overload heal: `Some(epoch)` when a chat post at/after the run's first failure is known,
    /// `None` otherwise. The caller reads `posted`.
    pub posted_epoch: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainBinding {
    Unbound,
    Named(String),
    Unnamed,
}

impl MainBinding {
    fn as_arg(&self) -> Option<&str> {
        match self {
            MainBinding::Named(n) => Some(n),
            _ => None,
        }
    }
}

pub fn ledger_reading<'a>(seat: &str, now: f64, input: LedgerInput<'a>) -> ApiReading {
    let settings = input.settings;
    let state = input.state;
    if let Some(why) = input.why.clone() {
        return ApiReading::unknown(why);
    }
    let floor = now - state.window_s;
    let main = input.main.as_arg();
    if let MainBinding::Unnamed = input.main {
        let has_rows = state.seats.get(seat).is_some_and(|rows| rows.iter().any(|r| r.at >= floor));
        if has_rows {
            return ApiReading::unknown(
                "the seat's main session is not bound, so its requests cannot be counted as its own".to_owned(),
            );
        }
        return ApiReading { reading: Reading::Healthy, vendor: input.provider_from_record, ..ApiReading::healthy(0, ApiRun::default()) };
    }
    let vendor = input.provider_from_record.clone();
    let run = state.run(seat, floor, main);
    let count = run.count;
    let mut bar = settings.api_errors;
    let refusal = if count > 0 { run.sign.as_deref().and_then(refusal_of) } else { None };
    let over = count > 0 && run.sign.as_deref().is_some_and(oversize_of);
    if over { bar = 1; }
    let quiet_s = settings.api_no_success_s;
    let first = run.trying_since;
    let last = run.trying_last;
    let stalled = match (first, last) {
        (Some(f), Some(l)) => now - f >= quiet_s && now - l < quiet_s,
        _ => false,
    };
    let mut streak = count as i64 >= bar;
    let refusal_broken = refusal.is_some().then(|| {
        let held_s = first.map_or(f64::INFINITY, |f| now - f);
        // `run.last_ok` is the success that ENDED the trailing failures (health.rs `run`), so it never says
        // whether a request went through INSIDE this run: the age alone is the grace rule.
        let older_than_grace = held_s >= REFUSAL_BROKEN_AFTER_S;
        // A refusal inside REFUSAL_REPEAT_S of the one before it is the seat retrying one refused turn, not
        // three refusals of its own: they count once, so a burst of retries cannot page at once.
        let third_in_hour = state.refusal_count_in_window(seat, now, main, REFUSAL_BROKEN_WINDOW_S).0 >= REFUSAL_BROKEN_COUNT && run.last_ok.is_some();
        older_than_grace || third_in_hour
    });
    if let Some(broken) = refusal_broken {
        streak = broken;
    }
    let overload = count > 0 && run.sign.as_deref().is_some_and(is_upstream_overload);
    let mut overload_held: Option<i64> = None;
    let mut healed_by_post = false;
    if overload {
        if let Some(f) = first {
            healed_by_post = input.posted_epoch.is_some_and(|p| p >= f);
            let after_s = settings.overload_broken_after_s;
            if healed_by_post || now - f < after_s {
                streak = false;
            } else { overload_held = Some(((now - f) / 60.0) as i64); }
        }
    }
    let remedy = if count > 0 { sign_remedy(run.sign.as_deref()) } else { None };
    let wait_until = if count > 0 { state.retry.get(seat).copied() } else { None };
    let retry_after_s = if count > 0 { state.retry_s.get(seat).copied() } else { None };
    let provider = if count > 0 {
        input
            .provider_from_record
            .clone()
            .filter(|p| !p.trim().is_empty())
            .or_else(|| state.provider.get(seat).cloned())
    } else {
        None
    };

    let mut words = if stalled && !streak {
        format!(
            "no request went through in {} min while it kept sending: {} failed, {} held by fleet's limiter",
            ((now - first.unwrap_or(now)) / 60.0) as i64,
            count,
            run.held
        )
    } else {
        format!("{count} consecutive failed request(s)")
    };
    if let Some(code) = &refusal {
        let since_hm = first.map_or_else(|| "?".to_owned(), clock_hm);
        let held_min = ((now - first.unwrap_or(now)) / 60.0) as i64;
        // The count arm's own word: it names the refusals of the hour and their newest, never this run's age
        // when a later request answered it.
        let (n, newest) = state.refusal_count_in_window(seat, now, main, REFUSAL_BROKEN_WINDOW_S);
        // What FIRED says itself: the third-in-the-hour arm names how often the refusals came and when the
        // newest was; the grace arm names how long this one has stood with no request gone through.
        let stood = if n >= REFUSAL_BROKEN_COUNT {
            let when = newest.map_or_else(|| "?".to_owned(), clock_hm);
            format!("{n} refusals in the last hour, the newest {when}")
        } else {
            format!("a retry did not pass for {held_min} min")
        };
        words = format!("content refusal ({code}): the provider refused the seat's context; {stood} (since {since_hm}). {words}");
    } else if over {
        words = format!("request over its cap: fleet's proxy refused the seat's request for its size; retrying it cannot pass, a fold can. {words}");
    } else if count > 0 && run.sign.as_deref().and_then(|s| s.split_whitespace().nth(1)) == Some(CREDIT_CLASS) {
        words = format!("{CREDIT_EMPTY}: the vendor refuses each request until it is renewed or topped up. {words}");
    } else if remedy == Some("wait") {
        let prov = provider.clone().unwrap_or_else(|| "upstream".to_owned());
        let hold_words = if let (Some(wu), Some(ra)) = (wait_until, retry_after_s) {
            format!("proxy hold until {} (Retry-After {}s)", clock_hm(wu), ra)
        } else if let Some(wu) = wait_until {
            format!("proxy hold until {}", clock_hm(wu))
        } else if run.held > 0 && !run.gates.is_empty() {
            format!("proxy hold ({})", run.gates.join(", "))
        } else if run.held > 0 {
            format!("proxy hold (limiter held {})", run.held)
        } else {
            "proxy hold active (no Retry-After reported)".to_owned()
        };
        words = format!("upstream overload ({prov}; {hold_words}): {words}");
        if healed_by_post {
            words.push_str(" (the seat posted to chat after the run, so it is sending, not broken)");
        } else if let Some(mins) = overload_held {
            words.push_str(&format!(" for {mins} min, past overload grace"));
        } else if overload { words.push_str(" (within overload grace: not paged yet)"); }
    }
    if count > 0 {
        if let Some(sign) = &run.sign {
            words.push_str(&format!(", all the same error ({sign})"));
        } else { words.push_str(", not all the same error"); }
    }
    if run.held > 0 && (streak || !stalled) {
        words.push_str(&format!(
            "; limiter held {} (fleet's key gate answered, nothing reached the upstream)",
            run.held
        ));
    }
    if count > 0 || run.held > 0 {
        if let Some(size) = run.last_ok_size {
            words.push_str(&format!("; the last request that went through sent {size} tokens"));
        }
    }

    let firing = streak || stalled;
    ApiReading {
        reading: if firing { Reading::Unwell(words.clone()) } else { Reading::Healthy },
        text: words,
        remedy: remedy.map(|r| r.to_owned()),
        remedies: sign_remedies(run.sign.as_deref()).into_iter().map(str::to_owned).collect(),
        wait_until,
        retry_after_s,
        provider,
        vendor,
        cause: if count > 0 { run.sign.clone() } else { None },
        refusal: refusal.clone(),
        since: run.since,
        count,
        bar,
        held: run.held,
        gates: run.gates.clone(),
        trying_last: run.trying_last,
        last_ok: run.last_ok,
        last_ok_size: run.last_ok_size,
        source_session: run.source_session,
        checkpoint: None,
        usage_limited: run.usage_limited,
        accounts: run.accounts,
    }
}


pub type Ending = serde_json::Value;

/// `got` is the ledger reading; `ended` is the seat's newest API-error ending (or `None`);
/// `rested`/`aside` are the hold and archive skips; `proxy_hold` is `(deadline, unread_reason)`.
#[allow(clippy::too_many_arguments)]
pub fn turn_reading(
    now: f64,
    mut got: ApiReading,
    ended: Option<&Ending>,
    rested: Option<&str>,
    aside: Option<&str>,
    proxy_hold: Option<(Option<f64>, Option<String>)>,
    settings: &ApiSettings,
    source_session_fallback: Option<String>,
) -> ApiReading {
    let Some(ending) = ended else { return got };
    if rested.is_some() || aside.is_some() { return got; }
    let at = ending.get("at").and_then(as_f64_nonbool);
    let Some(at) = at else { return got };
    let age = now - at;
    let (kind, remedy, fallback) = ending_remedy(ending);
    let mut age_min = settings.errored_min * 60.0;
    let delay = settings.transient_resume_after_s;
    if fallback { age_min = age_min.min(delay); }
    if age < age_min { return got; }
    let ledger = got.reading.is_unwell();
    if ledger {
        if let Some(since) = got.since {
            if at < since { return got; }
        }
    }
    let full = ending.get("text").and_then(|t| t.as_str()).unwrap_or("").to_owned();
    let mut wait_until: Option<f64> = None;
    let mut hold_unread: Option<String> = None;
    let mut walled: Option<f64> = None;
    let mut remedy_owned = remedy.map(|r| r.to_owned());
    if remedy == Some("continue") {
        if let Some((wu, hu)) = &proxy_hold {
            wait_until = *wu;
            hold_unread = hu.clone();
        }
        if kind == "rate limit" || matches!(ending.get("error").and_then(|e| e.as_str()), Some("vendor_resource_exhausted") | Some("vendor_unavailable")) {
            let retry = got.wait_until;
            let structured = wait_until.is_some() || retry.is_some();
            let from_ending = if kind == "rate limit" {
                stated_end(&full, at)
            } else {
                ending.get("retry_after_s").and_then(|v| v.as_i64()).filter(|s| *s >= 0).map(|s| at + s as f64)
            };
            if kind == "rate limit" {
                // No failed request need be in the ledger.
                let zone = got.provider.as_deref().or(got.vendor.as_deref()).and_then(|p| vendor_zone(p, &settings.vendor_reset_zone));
                // The ending, not this tick, fixes the omitted date/year. Re-reading a wall after
                // midnight or during grace must neither roll it forward nor lose the grace.
                let (dated, unreadable) = ahead(text_reset(&full, at, zone.as_deref(), false), at);
                walled = dated;
                if let Some(why) = unreadable.filter(|_| !structured) { hold_unread = Some(why); }
            }
            let dated = walled.map(|w| w + settings.dated_wait_grace_s);
            for d in [retry, from_ending, dated].into_iter().flatten() {
                if wait_until.is_none_or(|w| d > w) { wait_until = Some(d); }
            }
        }
        if hold_unread.is_some() {
            remedy_owned = None;
        } else if wait_until.is_none() && fallback {
            wait_until = Some(at + delay);
        } else if wait_until.is_none() && kind == "rate limit" { remedy_owned = None; }
    }
    let snippet: String = full.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
    let mut words = format!(
        "its last turn ended on an API error at {} and nothing has run in its session since ({} min): \"{snippet}\"",
        clock_hm(at),
        (age / 60.0) as i64
    );
    if credit_empty(&full) { words = format!("{CREDIT_EMPTY}: {words}"); }
    if let (Some(w), Some("continue")) = (walled, remedy_owned.as_deref()) {
        words.push_str(&format!("; it is walled until {} by its error's stated wait", crate::pytext::epoch_ts(w)));
    }
    words.push_str(&match remedy_owned.as_deref() {
        Some("fold") => "; its context is too large for its route, so no retry can pass: a fold can".to_owned(),
        Some("continue") => {
            let at_word = wait_until.map(|w| format!(" at {}", clock_hm(w))).unwrap_or_else(|| " now".to_owned());
            format!("; one continue is eligible{at_word}")
        }
        _ => match &hold_unread {
            Some(hu) => format!("; {hu}"),
            None => "; fleet has no remedy for this error".to_owned(),
        },
    });
    let identity = ending
        .get("uuid")
        .and_then(|u| u.as_str())
        .map(|u| u.to_owned())
        .unwrap_or_else(|| full.clone());
    let mark = &fleetd_infra::crypto::sha256_hex(format!("{identity:?}{:?}", at).as_bytes())[..16];
    let turn_cause = format!("turn error ({kind}) #{mark}");
    if ledger {
        if remedy_owned.as_deref() != Some("fold") || got.remedy.as_deref() != Some("fold") {
            let prior_text = got.text.clone();
            got.reading = Reading::Unwell(format!("{prior_text}; {words}"));
            got.text = format!("{prior_text}; {words}");
            got.remedy = remedy_owned.clone();
            got.wait_until = wait_until;
            if remedy_owned.as_deref() != Some("fold") { got.cause = Some(turn_cause); }
        }
        return got;
    }
    let session = ending.get("session").and_then(|s| s.as_str()).map(|s| s.to_owned());
    got.reading = Reading::Unwell(words.clone());
    got.text = words;
    got.remedy = remedy_owned;
    got.wait_until = wait_until;
    got.cause = Some(turn_cause);
    got.source_session = session.or(source_session_fallback).or(got.source_session);
    got.since = Some(at);
    got
}


#[derive(Debug, Clone, Default)]
pub struct PaneWatch {
    /// The current stuck stretch for a seat (`_pane[seat]`).
    pub stuck: std::collections::BTreeMap<String, StuckStretch>,
    /// The last pane look for a seat, `(at, reading)` (`_look[seat]`); `reading.live` says it may not be held.
    pub look: std::collections::BTreeMap<String, (f64, PaneRecord)>,
    pub prompt_answers: std::collections::BTreeMap<String, std::collections::BTreeMap<String, PromptReply>>,
    /// Whether the last tail read of a seat's pane showed Claude Code's account question; no entry when the last look read none.
    pub account: std::collections::BTreeMap<String, bool>,
    pub asked: std::collections::BTreeMap<String, Result<Option<Asked>, String>>,
    /// The seats whose last read screen shows neither an input box nor anything else the reader knows.
    pub unknown: std::collections::BTreeSet<String>,
    /// The permission page ([`crate::cliprompt::permission`]) each seat's one Esc went into, while it stands.
    pub dismissed: std::collections::BTreeMap<String, String>,
    /// Per-seat memoized pure screen evaluation keyed by `(settings_sig, tail)`, reused only when both match byte-for-byte.
    pub(crate) screen_cache: std::collections::BTreeMap<String, (u64, String, ScreenEval)>,
    /// Optional monotonic signature set by `healthtick::Tick` for the current seat's `PaneSettings`; None disables cross-call memoization.
    pub(crate) screen_sig: Option<u64>,
}

/// Pure deterministic screen classifications of one `(tail, PaneSettings)` pair, computed once per changed screen instead
/// of re-running `pane_mark`, `asking`, `permission`, `accountpage`, and `claude_box_live` 3–4 times per seat per pass.
#[derive(Debug, Clone)]
pub(crate) struct ScreenEval {
    blank: bool,
    mark: Option<(String, String)>,
    unknown: bool,
    asked_prompt: Option<(String, Vec<crate::cliprompt::Choice>, bool)>,
    shown_prompt: Option<crate::cliprompt::Prompt>,
    at_account: Option<bool>,
    at_agy_signin: bool,
    at_folder_gone: bool,
    permission: Option<crate::cliprompt::Permission>,
}

impl ScreenEval {
    fn compute(tail: &str, settings: &PaneSettings) -> Self {
        let blank = tail.trim().is_empty();
        let mark = pane_mark(tail, settings);
        let unknown = mark
            .as_ref()
            .is_some_and(|(kind, _)| kind == "frozen" || kind == UNDRAWN)
            && !crate::host::claude_box_live(tail);
        let shown_prompt = mark.as_ref().and_then(|(kind, _)| {
            if kind == "prompt" {
                crate::cliprompt::asking(tail, &settings.prompts).cloned()
            } else {
                None
            }
        });
        let asked_prompt = if blank {
            None
        } else {
            shown_prompt
                .as_ref()
                .filter(|p| !p.helper_page())
                .map(|p| (crate::cliprompt::asks(tail, p), crate::cliprompt::choices(tail, p), p.answer.is_some()))
        };
        let at_account = if blank {
            None
        } else {
            settings.account.as_ref().map(|(rows, pages)| {
                crate::accountpage::read(tail, *rows, pages).is_some()
                    || crate::accountpage::unknown(tail, 1, pages, &settings.prompts).is_some()
            })
        };
        let at_agy_signin = settings.agy_signin && agy_pane_login_refusal(tail).is_some();
        let at_folder_gone = pane_folder_gone(tail).is_some();
        let permission = (!settings.prompts.is_empty())
            .then(|| crate::cliprompt::permission(tail))
            .flatten();
        ScreenEval { blank, mark, unknown, asked_prompt, shown_prompt, at_account, at_agy_signin, at_folder_gone, permission }
    }
}

fn eval_screen(watch: &mut PaneWatch, seat: &str, tail: &str, settings: &PaneSettings, settings_sig: Option<u64>) -> ScreenEval {
    if let Some(sig) = settings_sig {
        if let Some((cached_sig, cached_tail, cached_eval)) = watch.screen_cache.get(seat) {
            if *cached_sig == sig && cached_tail == tail {
                return cached_eval.clone();
            }
        }
        let eval = ScreenEval::compute(tail, settings);
        watch.screen_cache.insert(seat.to_owned(), (sig, tail.to_owned(), eval.clone()));
        return eval;
    }
    ScreenEval::compute(tail, settings)
}

/// Memoized [`pane_mark`] backed by `PaneWatch::screen_cache`, shared by held (`rested`) and unheld (`pane`) reads.
pub(crate) fn eval_screen_mark(
    watch: &mut PaneWatch,
    seat: &str,
    tail: &str,
    settings: &PaneSettings,
    settings_sig: Option<u64>,
) -> Option<(String, String)> {
    eval_screen(watch, seat, tail, settings, settings_sig).mark
}

/// Apply one pass's pure [`ScreenEval`] (or read error) to `watch.unknown` and `watch.asked`.
fn note_asked_eval(watch: &mut PaneWatch, seat: &str, now: f64, eval: Result<&ScreenEval, String>) {
    watch.unknown.remove(seat);
    if eval.as_ref().is_ok_and(|e| e.unknown) {
        watch.unknown.insert(seat.to_owned());
    }
    let got = eval.and_then(|e| {
        if e.blank {
            return Err("its screen reads blank".to_owned());
        }
        match e.mark.as_ref() {
            Some((kind, why)) if kind == NARROW => Err(why.clone()),
            Some((kind, _)) if kind == "prompt" => Ok(e.asked_prompt.clone()),
            _ => Ok(None),
        }
    });
    let before = watch.asked.remove(seat);
    let got = got.map(|asks| asks.map(|(words, choices, answered)| {
        let since = match before { Some(Ok(Some(b))) if b.words == words => b.since, _ => now };
        Asked { words, choices, since, answered }
    }));
    watch.asked.insert(seat.to_owned(), got);
}

/// One question a CLI waits on in its own pane, whoever is owed what: the console's On You page names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Asked {
    /// The question in the page's own words ([`crate::cliprompt::asks`]); empty when they are off the screen.
    pub words: String,
    /// The options he may choose from away from the pane ([`crate::cliprompt::choices`]).
    pub choices: Vec<crate::cliprompt::Choice>,
    /// When a look first read it.
    pub since: f64,
    /// Fleet has an answer of its own for it, so it waits on a person only once it has stood `prompt_stall_s` (60 s).
    pub answered: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PromptReply {
    pub last_at: f64,
    pub open: bool,
    pub typed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StuckStretch {
    pub since: f64,
    pub tail: String,
    pub mark: String,
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PaneRecord {
    pub firing: Option<bool>,
    pub reading: Option<String>,
    pub why: Option<String>,
    pub since: Option<f64>,
    /// `live` marks a look that must not be held (a live-CLI arm); absent otherwise.
    pub live: bool,
    /// The age of the pane look behind a held reading (`looked_s`); the fresh look is `0.0`.
    pub looked_s: f64,
    /// A line this look owes the seat itself; on the fresh look only.
    pub say: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PaneSettings {
    pub pane_every_s: f64,
    pub pane_min_s: f64,
    pub prompts: Vec<crate::cliprompt::Prompt>,
    pub prompt_stall_s: f64,
    pub prompt_repeat_s: f64,
    /// `seats.frame_stale_s`: how long the same screen of a helper's page must stand before Esc goes in ([`page_look`]). 0: never.
    pub page_still_s: f64,
    /// `seats.pane_chrome_patterns`: the status bars a CLI draws under its composer, skipped as the box edge is.
    pub chrome: PaneChrome,
    /// The seat's CLI's `seats.vendor_cli_idle_marker` patterns (crate::cliprompt `markers_for`): a tail at that empty
    /// prompt is between turns whatever bar is under it. None: the rows decide, as before.
    pub idle: Vec<String>,
    /// [`MIN_COLS_KEY`]: the narrowest screen, in columns, whose missing prompt reads frozen; a narrower one reads too
    /// narrow to read (UNKNOWN). 0: every width is read (the rollback).
    pub min_cols: usize,
    /// Claude Code's account question, as (the rows a page may end above, its pages), for a seat that can stand at it: its pane is
    /// read though no row is owed to it. None: another CLI's seat, read only with rows owed.
    pub account: Option<(usize, crate::accountpage::Pages)>,
    pub agy_signin: bool,
    pub vendor_cli: bool,
}

/// Minimum readable pane width: the widest row the pane grammar must see whole to judge a pane, Claude Code's spinner
/// (`✻ Pondering… (4m 32s · ↓ 114.0k tokens)`, 39 columns), fits; Devin's status bar (42 and up) already wraps below it.
pub const MIN_COLS_DEFAULT: usize = 40;

impl Default for PaneSettings {
    fn default() -> Self {
        PaneSettings { pane_every_s: 60.0, pane_min_s: 600.0, prompts: Vec::new(), prompt_stall_s: 60.0, prompt_repeat_s: 900.0, page_still_s: 600.0, chrome: PaneChrome::default(), idle: Vec::new(), min_cols: MIN_COLS_DEFAULT, account: None, agy_signin: false, vendor_cli: false }
    }
}

fn aged(reading: Option<String>, age: f64) -> Option<String> {
    reading.map(|r| if r.is_empty() { r } else { format!("{r} (its pane was read {}s ago)", age as i64) })
}

/// The gated-typer callback `pane_reading`/`look_now` take: `(seat, prompt) -> the keys to type`, or `None` to only read.
type AnswerFn<'a> = &'a mut dyn FnMut(&str, &crate::cliprompt::Prompt) -> Result<String, String>;
type PromptAnswer<'a> = Option<AnswerFn<'a>>;

/// The seat's own turn sensor `pane_reading`/`look_now` take: the words of a turn running now (its hook record's BUSY or
/// WORKING, crate::gather::session_hook_turn), or `None` when its hooks do not say so.
pub type LiveTurn<'a> = Option<&'a mut dyn FnMut() -> Option<String>>;

#[allow(clippy::too_many_arguments)]
pub fn pane_reading<F, O>(watch: &mut PaneWatch, seat: &str, now: f64, settings: &PaneSettings, look: &mut F, owed: &mut O, answer: PromptAnswer<'_>, live: LiveTurn<'_>) -> PaneRecord
where
    F: FnMut() -> (Option<String>, Option<String>),
    O: FnMut() -> (Option<bool>, Option<String>),
{
    let every = settings.pane_every_s;
    if let Some((at, held)) = watch.look.get(seat) {
        if !held.live && every > 0.0 && now - *at < every {
            let age = now - *at;
            let mut out = held.clone();
            out.looked_s = age;
            out.say = None;
            out.reading = aged(held.reading.clone(), age);
            return out;
        }
    }
    let settings_sig = watch.screen_sig;
    let got = look_now(watch, seat, now, settings, settings_sig, look, owed, answer, live);
    watch.look.insert(seat.to_owned(), (now, got.clone()));
    let mut out = got;
    out.looked_s = 0.0;
    out
}

#[allow(clippy::too_many_arguments)]
fn look_now<F, O>(watch: &mut PaneWatch, seat: &str, now: f64, settings: &PaneSettings, settings_sig: Option<u64>, look: &mut F, owed: &mut O, mut answer: PromptAnswer<'_>, mut live: LiveTurn<'_>) -> PaneRecord
where
    F: FnMut() -> (Option<String>, Option<String>),
    O: FnMut() -> (Option<bool>, Option<String>),
{
    let (held, owed_why) = owed();
    let Some(held) = held else {
        note_asked_eval(watch, seat, now, Err(owed_why.clone().unwrap_or_else(|| "the tasks did not read".to_owned())));
        return PaneRecord { firing: None, why: owed_why, ..Default::default() };
    };
    watch.account.remove(seat);
    let first = (!held && (settings.account.is_some() || settings.agy_signin || settings.vendor_cli || !settings.prompts.is_empty())).then(&mut *look);
    let mut cached_eval: Option<ScreenEval> = None;
    if let Some((tail, why)) = &first {
        match tail.as_deref() {
            Some(t) => {
                let ev = eval_screen(watch, seat, t, settings, settings_sig);
                note_asked_eval(watch, seat, now, Ok(&ev));
                cached_eval = Some(ev);
            }
            None => {
                note_asked_eval(watch, seat, now, Err(why.clone().unwrap_or_else(|| "the pane did not read".to_owned())));
            }
        }
    }
    let urgent_unowed = cached_eval.as_ref().is_some_and(|ev| {
        ev.at_account.unwrap_or(false) || ev.at_agy_signin || ev.at_folder_gone || ev.permission.is_some()
    });
    if !held && !urgent_unowed {
        if settings.account.is_some() && cached_eval.as_ref().is_some_and(|ev| !ev.blank) {
            watch.account.insert(seat.to_owned(), false);
        }
        watch.stuck.remove(seat);
        return benign("no rows are owed to it");
    }
    let (tail, why) = first.unwrap_or_else(&mut *look);
    let eval = match (&tail, cached_eval) {
        (Some(_), Some(ev)) => {
            if held { note_asked_eval(watch, seat, now, Ok(&ev)); }
            Some(ev)
        }
        (Some(t), None) => {
            let ev = eval_screen(watch, seat, t, settings, settings_sig);
            if held { note_asked_eval(watch, seat, now, Ok(&ev)); }
            Some(ev)
        }
        (None, _) => {
            if held { note_asked_eval(watch, seat, now, Err(why.clone().unwrap_or_else(|| "the pane did not read".to_owned()))); }
            None
        }
    };
    if let Some(at) = eval.as_ref().and_then(|ev| ev.at_account) {
        watch.account.insert(seat.to_owned(), at);
    }
    let (Some(tail), Some(eval)) = (tail, eval) else {
        return PaneRecord {
            firing: None,
            why: Some(why.unwrap_or_else(|| "the pane did not read".to_owned())),
            ..Default::default()
        };
    };
    if let Some(page) = eval.permission.as_ref() {
        return permission_look(watch, seat, now, settings, page, look, answer);
    }
    watch.dismissed.remove(seat);
    let marked = eval.mark;
    let shown = eval.shown_prompt.as_ref();
    prompt_appearance(watch, seat, shown.map(|p| if p.helper_page() { PAGE_REPLY } else { p.text.as_str() }));
    let Some((kind, words)) = marked else {
        watch.stuck.remove(seat);
        return benign("a prompt is on the pane");
    };
    if let Some(page) = shown.filter(|p| p.helper_page()) {
        return page_look(watch, seat, now, settings, &tail, page, &words, look, answer, live);
    }
    if kind == NARROW {
        return unread(watch, seat, words);
    }
    if kind == "frozen" || kind == "busy" || kind == UNDRAWN {
        if let Some(turn) = live.as_mut().and_then(|turn| turn()) {
            watch.stuck.remove(seat);
            let row = words.split_once(": ").map_or(words.as_str(), |(_, row)| row);
            return benign(&format!("its own hooks read a turn running ({turn}), so its still pane is working, not stuck (its last row: {row})"));
        }
    }
    let mut words = words;
    if kind == "prompt" {
        if let Some(prompt) = shown {
            if prompt.answer.is_some() {
                let answers = watch.prompt_answers.entry(seat.to_owned()).or_default();
                let reply = answers.entry(prompt.text.clone()).or_default();
                if reply.open {
                    words = if reply.typed {
                        format!("{words}; its answer `{}` was typed", prompt.spelled)
                    } else {
                        format!("{words}; its answer `{}` was already tried", prompt.spelled)
                    };
                } else if reply.last_at > 0.0 && now - reply.last_at < settings.prompt_repeat_s {
                    words = format!("{words}; its answer `{}` is not typed again within {:.0} s of the last try", prompt.spelled, settings.prompt_repeat_s);
                } else if let Some(answer_fn) = answer.as_mut() {
                    match answer_fn(seat, prompt) {
                        Ok(said) => {
                            words = format!("{words}; {said}");
                            reply.typed = true;
                        }
                        Err(why) => {
                            words = format!("{words}; its answer `{}` was not typed: {why}", prompt.spelled);
                            reply.typed = false;
                        }
                    }
                    reply.last_at = now;
                    reply.open = true;
                } else {
                    words = format!("{words}; its answer `{}` was not typed: no gated prompt typer is bound", prompt.spelled);
                }
            }
        }
    }
    let words = words;
    match watch.stuck.get(seat) {
        None => stretch_starts(watch, seat, &tail, &kind, &words, now),
        Some(prior) if prior.tail != tail => stretch_starts(watch, seat, &tail, &kind, &words, now),
        Some(prior) => {
            let prior = prior.clone();
            if kind == "error" { return firing_read(Some(words), Some(prior.since)); }
            // A CLI's own question the pane keeps showing reads blocked after `prompt_stall_s` (60 s), not the frozen
            // pane's minutes: a permission or trust dialog is the seat waiting on a person, so it pages far sooner.
            let stall_s = if kind == "prompt" { settings.prompt_stall_s } else { settings.pane_min_s };
            if now - prior.since < stall_s {
                return PaneRecord { firing: Some(false), reading: Some(words), ..Default::default() };
            }
            if prior.confirmed { return stuck_read(&kind, &words, now, &prior.since); }
            // ONE MORE LOOK BEFORE IT PAGES: the held look and the one before it may both be a host's stale screen, so the
            // pane is read again now, past `pane_every_s`'s hold.
            let (again, why2) = look();
            let Some(again) = again else {
                return PaneRecord {
                    firing: None,
                    since: None,
                    why: Some(format!(
                        "the confirming re-read did not read: {}",
                        why2.unwrap_or_else(|| "the pane did not read".to_owned())
                    )),
                    ..Default::default()
                };
            };
            if again != tail {
                return match pane_mark(&again, settings) {
                    None => {
                        watch.stuck.remove(seat);
                        benign("a prompt is on the pane")
                    }
                    Some((mkind, mwords)) if mkind == NARROW => unread(watch, seat, mwords),
                    Some((mkind, mwords)) => stretch_starts(watch, seat, &again, &mkind, &mwords, now),
                };
            }
            if let Some(s) = watch.stuck.get_mut(seat) { s.confirmed = true; }
            stuck_read(&kind, &words, now, &prior.since)
        }
    }
}

/// Claude Code asks before a command and the agent stands.
fn permission_look<F>(watch: &mut PaneWatch, seat: &str, now: f64, settings: &PaneSettings, page: &crate::cliprompt::Permission, look: &mut F, answer: PromptAnswer<'_>) -> PaneRecord
where
    F: FnMut() -> (Option<String>, Option<String>),
{
    let words = format!("blocked at a CLI prompt: a permission question about {:?}", page.command);
    let Some(since) = watch.stuck.get(seat).filter(|s| s.tail == page.page).map(|s| s.since) else {
        watch.dismissed.remove(seat);
        return stretch_starts(watch, seat, &page.page, "prompt", &words, now);
    };
    if watch.dismissed.get(seat) == Some(&page.page) {
        return firing_read(Some(format!("{words}; esc went in once and it still stands")), Some(since));
    }
    let stood = now - since;
    if stood < 2.0 * settings.prompt_stall_s {
        return PaneRecord { firing: Some(false), reading: Some(words), ..Default::default() };
    }
    match look() {
        (Some(again), _) if crate::cliprompt::permission(&again).is_some_and(|a| a.page == page.page) => {}
        (again, why) => return PaneRecord { firing: None, why: Some(why.unwrap_or_else(|| if again.is_some() { "the question left the pane or changed" } else { "the pane did not read" }.to_owned())), ..Default::default() },
    }
    let left = answer.map_or_else(|| Err("no gated prompt typer is bound".to_owned()), |answer| answer(seat, &crate::cliprompt::dismiss_row()));
    match left {
        Ok(_) => {
            watch.dismissed.insert(seat.to_owned(), page.page.clone());
            let say = format!("[fleet seat-health] a permission question stood in your window for {}s and was answered No (esc): {:?}. The form that asks nothing: give long text on stdin with a quoted heredoc, as in `fleet chat post --stdin <<'EOF'`.", stood as i64, page.command);
            PaneRecord { firing: Some(false), reading: Some(format!("{words}; esc dismissed it")), say: Some(say), ..Default::default() }
        }
        Err(why) => firing_read(Some(format!("{words}; esc was not pressed: {why}")), Some(since)),
    }
}

/// The one memory of what was pressed on a seat's helper pages, whichever of them shows: two of them are one stand.
const PAGE_REPLY: &str = "a helper's page";

/// A SEAT LEFT IN A HELPER'S PAGE. Esc goes in once per stand, through the same gated typer as an answer, and only
/// when the same screen has stood `page_still_s` (Devin redraws its timers over a page while a turn or that helper
/// runs) AND the seat's own hooks name no running turn: Esc on a finished helper's page while the turn runs was
/// never seen, so it is never tried here. When the input box is not back after it, nothing more is pressed and the
/// reading fires, which tells the seat's lead once.
#[allow(clippy::too_many_arguments)]
fn page_look<F>(watch: &mut PaneWatch, seat: &str, now: f64, settings: &PaneSettings, tail: &str, page: &crate::cliprompt::Prompt, words: &str, look: &mut F, answer: PromptAnswer<'_>, live: LiveTurn<'_>) -> PaneRecord
where
    F: FnMut() -> (Option<String>, Option<String>),
{
    let reply = watch.prompt_answers.get(seat).and_then(|all| all.get(PAGE_REPLY)).copied().unwrap_or_default();
    let stretch = watch.stuck.get(seat).cloned();
    if reply.open {
        let (words, since) = stretch.map_or((words.to_owned(), reply.last_at), |s| (s.mark, s.since));
        return firing_read(Some(words), Some(since));
    }
    let Some(since) = stretch.filter(|s| s.tail == tail).map(|s| s.since) else {
        return stretch_starts(watch, seat, tail, "prompt", words, now);
    };
    let waits = |why: &str| PaneRecord { firing: Some(false), reading: Some(format!("{words}{why}")), ..Default::default() };
    if settings.page_still_s <= 0.0 {
        return if now - since < settings.pane_min_s { waits("") } else { firing_read(Some(format!("{words}; seats.frame_stale_s is 0, so no esc is pressed")), Some(since)) };
    }
    if now - since < settings.page_still_s {
        return waits("");
    }
    if let Some(turn) = live.and_then(|turn| turn()) {
        return waits(&format!("; its own hooks read a turn running ({turn}), so no esc is pressed"));
    }
    if reply.last_at > 0.0 && now - reply.last_at < settings.prompt_repeat_s {
        return waits(&format!("; esc brought it back before and is not pressed again within {:.0} s of the last try", settings.prompt_repeat_s));
    }
    match look() {
        (Some(again), _) if again == tail => {}
        (Some(again), _) => return match pane_mark(&again, settings) {
            Some((_, words)) => stretch_starts(watch, seat, &again, "prompt", &words, now),
            None => { watch.stuck.remove(seat); benign("a prompt is on the pane") }
        },
        (None, why) => return PaneRecord { firing: None, why: Some(format!("the confirming re-read did not read: {}", why.unwrap_or_else(|| "the pane did not read".to_owned()))), ..Default::default() },
    }
    let left = answer.map_or_else(|| Err("no gated prompt typer is bound".to_owned()), |answer| answer(seat, page));
    let stood = ((now - since) / 60.0) as i64;
    let replies = watch.prompt_answers.entry(seat.to_owned()).or_default();
    replies.insert(PAGE_REPLY.to_owned(), PromptReply { last_at: now, open: left.is_err(), typed: left.is_ok() });
    match left {
        Ok(_) => {
            watch.stuck.remove(seat);
            benign(&format!("it stood in a helper's page for {stood}m ({:?}); esc brought its input box back", page.text))
        }
        Err(why) => {
            let words = format!("it stands in a helper's page since {stood}m ({:?}) and esc did not bring its input box back: {why}. Nothing more is pressed; look at its pane, `fleet seat key {seat} esc` goes back one page", page.text);
            if let Some(stretch) = watch.stuck.get_mut(seat) { stretch.mark.clone_from(&words); }
            firing_read(Some(words), Some(since))
        }
    }
}

fn prompt_appearance(watch: &mut PaneWatch, seat: &str, current: Option<&str>) {
    if let Some(answers) = watch.prompt_answers.get_mut(seat) {
        for (question, reply) in answers.iter_mut() {
            if Some(question.as_str()) != current { reply.open = false; }
        }
    }
}

/// A screen that gives no verdict ([`no_verdict`]): UNKNOWN with its reason, no stretch kept, so nothing pages and nothing advises a relaunch.
fn unread(watch: &mut PaneWatch, seat: &str, words: String) -> PaneRecord {
    watch.stuck.remove(seat);
    PaneRecord { firing: None, why: Some(words), ..Default::default() }
}

fn benign(words: &str) -> PaneRecord {
    PaneRecord { firing: Some(false), reading: Some(words.to_owned()), ..Default::default() }
}

fn firing_read(words: Option<String>, since: Option<f64>) -> PaneRecord {
    PaneRecord { firing: Some(true), reading: words, since, ..Default::default() }
}

fn stretch_starts(watch: &mut PaneWatch, seat: &str, tail: &str, kind: &str, words: &str, now: f64) -> PaneRecord {
    watch.stuck.insert(seat.to_owned(), StuckStretch { since: now, tail: tail.to_owned(), mark: words.to_owned(), confirmed: false });
    PaneRecord {
        firing: Some(kind == "error"),
        reading: Some(words.to_owned()),
        since: if kind == "error" { Some(now) } else { None },
        ..Default::default()
    }
}

fn stuck_read(kind: &str, words: &str, now: f64, since: &f64) -> PaneRecord {
    let words = if kind == "busy" { spinner_stale(words, ((now - since) / 60.0) as i64) } else { words.to_owned() };
    firing_read(Some(words), Some(*since))
}


#[derive(Debug, Clone, PartialEq)]
pub struct FoldReceipt {
    pub at: f64,
    pub new_session: String,
    pub harness_size: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FoldRecord {
    pub firing: Option<bool>,
    pub reading: String,
    pub why: Option<String>,
    pub since: Option<f64>,
    pub cause: Option<String>,
}

pub fn fold_reading(
    seat: &str,
    now: f64,
    receipt: Result<Option<FoldReceipt>, String>,
    live_fold: bool,
    state: &ApiState,
    fold_window_s: f64,
    fold_bound_tokens: i64,
) -> FoldRecord {
    let receipt = match receipt {
        Ok(Some(r)) => r,
        Ok(None) => {
            return FoldRecord { firing: Some(false), reading: "no fold or resume to watch".to_owned(), why: None, since: None, cause: None }
        }
        Err(why) => {
            return FoldRecord { firing: None, reading: "no fold or resume to watch".to_owned(), why: Some(why), since: None, cause: None }
        }
    };
    if now - receipt.at > fold_window_s {
        return FoldRecord {
            firing: Some(false),
            reading: format!("its last fold is older than {}s", fold_window_s as i64),
            why: None,
            since: None,
            cause: None,
        };
    }
    if !live_fold {
        return FoldRecord {
            firing: Some(false),
            reading: "the seat is not confirmed on the placed fold".to_owned(),
            why: None,
            since: None,
            cause: None,
        };
    }
    if let Some(size) = receipt.harness_size {
        if size > fold_bound_tokens {
            return FoldRecord {
                firing: Some(true),
                reading: format!("the fold reads {size} tokens, over its {fold_bound_tokens} bound"),
                why: None,
                since: Some(receipt.at),
                cause: Some("over-window".to_owned()),
            };
        }
    }
    let mut seen = false;
    let mut proven = false;
    if let Some(rows) = state.seats.get(seat) {
        for row in rows {
            if row.held {
                continue; // fleet's own gate answered it: neither the fold failing nor the fold proven
            }
            if row.at >= receipt.at && row.session.as_deref() == Some(receipt.new_session.as_str()) {
                seen = true;
                if !row.failed {
                    proven = true;
                    break;
                }
            }
        }
    }
    if !seen {
        return FoldRecord {
            firing: Some(false),
            reading: "no request has run on the placed fold".to_owned(),
            why: None,
            since: None,
            cause: None,
        };
    }
    if proven {
        return FoldRecord {
            firing: Some(false),
            reading: "a request on the placed fold succeeded".to_owned(),
            why: None,
            since: None,
            cause: None,
        };
    }
    FoldRecord {
        firing: Some(true),
        reading: "its requests after the fold failed".to_owned(),
        why: None,
        since: Some(receipt.at),
        cause: Some("first-request".to_owned()),
    }
}


pub fn memory_kb(pid: i64, proc_dir: &str) -> Option<i64> {
    let path = format!("{}/{}/status", proc_dir.trim_end_matches('/'), pid);
    let bytes = fleetd_infra::fs::read_regular(std::path::Path::new(&path)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut rss: Option<i64> = None;
    let mut swap: Option<i64> = None;
    for line in text.lines() {
        let (name, rest) = match line.split_once(':') {
            Some((n, r)) => (n, r),
            None => continue,
        };
        if name == "VmRSS" || name == "VmSwap" {
            let first = rest.split_whitespace().next();
            let v = first.and_then(|f| f.parse::<i64>().ok())?;
            if name == "VmRSS" {
                rss = Some(v);
            } else { swap = Some(v); }
            if rss.is_some() && swap.is_some() { break; }
        }
    }
    rss.map(|r| r + swap.unwrap_or(0))
}

pub fn ceilings(words: &[String]) -> std::collections::BTreeMap<String, i64> {
    let mut out = std::collections::BTreeMap::new();
    for word in words {
        let Some((name, value)) = word.split_once('=') else { continue };
        let Some(mb) = py_int(value) else { continue };
        if !name.trim().is_empty() && mb > 0 {
            out.insert(name.trim().to_owned(), mb * 1024);
        }
    }
    out
}

fn py_int(text: &str) -> Option<i64> {
    let s = text.trim();
    let (neg, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let digits: String = body.chars().filter(|c| *c != '_').collect();
    let v = digits.parse::<i64>().ok()?;
    Some(if neg { -v } else { v })
}


/// The doctor's verdict words (`doctor.py` `FAULT`/`UNKNOWN`/`OK`/`NA`).
pub const FAULT: &str = "FAULT";
pub const DOCTOR_UNKNOWN: &str = "UNKNOWN";
pub const OK: &str = "ok";
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub name: String,
    pub verdict: String,
    pub detail: String,
    pub remedy: String,
    pub would_do: Option<String>,
}

impl Check {
    fn new(name: &str, verdict: &str, detail: String) -> Self {
        Check { name: name.to_owned(), verdict: verdict.to_owned(), detail, remedy: String::new(), would_do: None }
    }
}

pub fn doctor_skills_link(record: &serde_json::Map<String, serde_json::Value>, status: crate::home::SkillsLinkStatus, detail: &str) -> Check {
    use crate::home::SkillsLinkStatus as S;
    match status {
        S::Missing => Check { name: "skills-link".into(), verdict: FAULT.into(), detail: detail.to_owned(), remedy: "the existing census owner may create only the absent skills symlink".into(), would_do: None },
        S::Noncanonical if record.get("harness").and_then(|v| v.as_str()) == Some(crate::recipe::VENDOR_CLI) => Check { name: "skills-link".into(), verdict: FAULT.into(), detail: format!("its skills folder does not resolve to the hub ({detail})"), remedy: "move the link or folder there aside, then `fleet skills sync --apply` links it to the hub".into(), would_do: None },
        S::Ok => Check::new("skills-link", OK, detail.to_owned()),
        S::Noncanonical | S::Unknown => Check::new("skills-link", DOCTOR_UNKNOWN, detail.to_owned()),
    }
}


const DEFAULT_LIMIT_RE: &str = r"(?i)you(?:'|\u{2019})?ve hit your [\w-]+ limit\b";
const RESET_CLOCK_RE: &str = r"(?i)\breset(?:s\s+(?P<at>at\s+)?|\s+(?P<at2>at)\s+)(?P<h>\d{1,2})(?::(?P<m>\d{2}))?\s*(?P<half>[ap])m\b(?:\s*\((?P<zone>[^)]+)\))?(?:\s*·\s*(?P<mo>\d{1,2})/(?P<d>\d{1,2})/(?P<y>\d{4}))?";
const COUNTDOWN_RE: &str = r"(?i)\breset\s+in\s+(?P<span>(?:\d+\s*(?:hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b[\s,]*)+)(?:\(\s*at\s+(?P<h>\d{1,2}):(?P<mi>\d{2})(?::(?P<se>\d{2}))?\s*(?P<zone>utc|gmt)\s*\))?";
const COUNTDOWN_UNIT_RE: &str = r"(?i)(\d+)\s*(hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b";
/// A quota wall that prints NO time, only its window: its reset is the family meter's, never a guess ([`quota_window`]).
const QUOTA_WINDOW_RE: &str = r"(?i)\byour\s+(daily|weekly|monthly)\s+usage\s+quota\s+has\s+been\s+exhausted";
const DATED_RESET_RE: &str = r"(?i)resets\s+([A-Z][a-z]{2})\s+(\d{1,2})(?:\s*(?:,|\bat\b)\s*)(\d{1,2})(?::(\d{2}))?\s*([ap])m\b(?:\s*\(([^)]+)\))?";
const ZONE_TOKEN_RE: &str = r"^[ \t]*(\([^)]*\)|[A-Za-z][\w/+:-]*|[+-][\d:]+)";
const ZONEINFO_DIR: &str = "/usr/share/zoneinfo";

#[derive(Debug, Clone, PartialEq)]
pub struct WallReset {
    pub at: Option<f64>,
    pub zone: Option<String>,
    pub why: String,
    pub banner: Option<String>,
    pub passed: bool,
    /// The instant the clause names, ahead or passed (`at` holds it only while it is ahead): what [`reset_of`] reads a
    /// passed reset as.
    pub stated: Option<f64>,
}

/// The one ANSI stripper (fleetd_bones), shared with the empty-prompt reader.
pub(crate) use fleetd_bones::seat_passes::strip_ansi;

/// This box's IANA zone (`TZ` if valid IANA with `/`, else `/etc/localtime` realpath after `/zoneinfo/`), or `None`.
pub fn local_zone(tz_env: Option<&str>, localtime_path: &std::path::Path) -> Option<String> {
    let zi = std::path::Path::new(ZONEINFO_DIR);
    let ok = |n: &str| !n.is_empty() && fleetd_infra::time::Zone::load(zi, n).is_ok();
    if let Some(n) = tz_env.map(|r| r.trim_start_matches(':').trim()).filter(|n| n.contains('/') && ok(n)) {
        return Some(n.to_owned());
    }
    let real = std::fs::canonicalize(localtime_path).ok()?;
    real.to_string_lossy().split_once("/zoneinfo/").and_then(|(_, n)| ok(n).then(|| n.to_owned()))
}

/// The IANA zone `<provider>=<zone>` words name for `provider`, resolving `local` via [`local_zone`].
pub fn vendor_zone(provider: &str, words: &[String]) -> Option<String> {
    let p = provider.trim();
    if p.is_empty() { return None; }
    for (name, zone) in words.iter().filter_map(|w| w.split_once('=')) {
        let z = zone.trim();
        if name.trim().eq_ignore_ascii_case(p) && !z.is_empty() {
            return if z.eq_ignore_ascii_case("local") {
                local_zone(std::env::var("TZ").ok().as_deref(), std::path::Path::new("/etc/localtime"))
            } else {
                Some(z.to_owned())
            };
        }
    }
    None
}

/// `(index, lines)` of the pane's current limit line in ANSI-stripped `lines`, or `None`: a limit line two turn ends
/// follow (its own turn's and a later one's) is no longer the newest turn's answer.
pub fn wall_at(tail: &str, pattern: Option<&str>, turn_end: Option<&str>) -> Result<(Option<usize>, Vec<String>), String> {
    let (at_line, ends, lines) = scan(tail, pattern, turn_end)?;
    Ok((at_line.filter(|_| ends < 2), lines))
}

fn scan(tail: &str, pattern: Option<&str>, turn_end: Option<&str>) -> Result<(Option<usize>, usize, Vec<String>), String> {
    let limit = fleetd_infra::regex::python(pattern.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_LIMIT_RE))?;
    let lines: Vec<String> = tail.lines().map(strip_ansi).collect();
    let at_line = lines.iter().rposition(|l| limit.is_match(l));
    let ends = match turn_end.filter(|s| !s.is_empty()) {
        Some(te) => {
            let end = fleetd_infra::regex::python(te)?;
            lines[at_line.map_or(0, |i| i + 1)..].iter().filter(|l| end.is_match(l)).count()
        }
        None => 0,
    };
    Ok((at_line, ends, lines))
}

pub fn ran_past(tail: &str, pattern: Option<&str>, turn_end: Option<&str>) -> bool {
    if turn_end.is_none_or(str::is_empty) {
        return false;
    }
    scan(tail, pattern, turn_end).is_ok_and(|(at_line, ends, _)| ends >= if at_line.is_none() { 1 } else { 2 })
}

fn local_to_utc(tz: &fleetd_infra::time::Zone, y: i64, mo: i64, d: i64, h: i64, mi: i64) -> Option<f64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) { return None; }
    let days = fleetd_infra::time::days_from_civil(y, mo, d);
    if fleetd_infra::time::civil_from_days(days) != (y, mo, d) { return None; }
    Some(tz.wall_to_utc(days * 86_400 + h * 3600 + mi * 60) as f64)
}

/// A Devin countdown clause ([`COUNTDOWN_RE`]) as its reset. With its UTC clock the clock is the instant and the countdown
/// only picks its day: the latest such clock no later than `now` + the countdown (the banner was drawn at or before this
/// read), so a clock already behind is `passed`, never rolled to tomorrow, and one past midnight is tomorrow's. With no
/// clock, the countdown counts from this read.
fn countdown(rx: &fleetd_infra::regex::Regex, wall: &str, now: f64) -> Option<WallReset> {
    let c = rx.captures(wall)?;
    let wall = wall.to_owned();
    let unit_rx = fleetd_infra::regex::python(COUNTDOWN_UNIT_RE).unwrap();
    let raw = c.get(0).map_or("", |m| m.as_str()).trim().to_owned();
    let span = c.name("span").map_or("", |m| m.as_str());
    let (mut total, mut finest): (i64, i64) = (0, 3600);
    for u in unit_rx.captures_iter(span) {
        let n: i64 = u[1].parse().unwrap_or(i64::MAX);
        let mult = match u[2].to_ascii_lowercase().as_bytes()[0] { b'h' => 3600, b'm' => 60, _ => 1 };
        finest = finest.min(mult);
        match n.checked_mul(mult).and_then(|s| total.checked_add(s)) {
            Some(t) => total = t,
            None => return Some(WallReset { at: None, zone: None, why: format!("the limit line's countdown is no duration ({raw})"), banner: Some(wall), passed: false, stated: None }),
        }
    }
    let Some(h) = c.name("h") else {
        let at = now + total as f64;
        return Some(WallReset { at: Some(at), zone: None, why: format!("resets in {total}s, counted from this read: {}", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: false, stated: Some(at) });
    };
    let num = |k: &str| c.name(k).and_then(|m| m.as_str().parse::<i64>().ok()).unwrap_or(0);
    let (hour, minute, second) = (h.as_str().parse::<i64>().unwrap_or(-1), num("mi"), num("se"));
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return Some(WallReset { at: None, zone: None, why: format!("the reset clause names no wall clock ({raw})"), banner: Some(wall), passed: false, stated: None });
    }
    let (day, clock) = ((now.floor() as i64).div_euclid(86_400), hour * 3600 + minute * 60 + second);
    // The countdown is printed rounded to its finest unit, so the clock may lie up to one such unit (a minute at least) past it.
    let latest = now + (total + finest.max(60)) as f64;
    let Some(at) = [day + 1, day, day - 1].into_iter().map(|d| (d * 86_400 + clock) as f64).find(|at| *at <= latest) else {
        return Some(WallReset { at: None, zone: None, why: format!("the reset clause names no instant this reader can date ({raw})"), banner: Some(wall), passed: false, stated: None });
    };
    if at <= now {
        return Some(WallReset { at: None, zone: Some("UTC".into()), why: format!("its reset {} (UTC) has passed", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: true, stated: Some(at) });
    }
    Some(WallReset { at: Some(at), zone: Some("UTC".into()), why: format!("resets {} (UTC)", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: false, stated: Some(at) })
}

/// The window a timeless quota wall names (`daily`, `weekly`, `monthly`; [`QUOTA_WINDOW_RE`]), or None.
pub fn quota_window(banner: &str) -> Option<String> {
    let rx = fleetd_infra::regex::python(QUOTA_WINDOW_RE).ok()?;
    rx.captures(banner).and_then(|c| c.get(1)).map(|m| m.as_str().to_ascii_lowercase())
}

/// The one quota window a refusal names (`5h`, `daily`, `weekly`, `monthly`), or None when it names none or more than one.
/// Only a limit's own name counts: a countdown ("resets in 5 hours") is how long is left, never which window is spent.
pub fn named_window(text: &str) -> Option<&'static str> {
    let rx = fleetd_infra::regex::python(r"(?i)\b(5-hour|daily|7-day|weekly|monthly)\b").ok()?;
    let named: std::collections::BTreeSet<&'static str> = rx.captures_iter(text)
        .filter_map(|c| c.get(1))
        .map(|m| match m.as_str().as_bytes()[0].to_ascii_lowercase() { b'5' => "5h", b'd' => "daily", b'7' | b'w' => "weekly", _ => "monthly" })
        .collect();
    named.first().copied().filter(|_| named.len() == 1)
}

pub fn pane_reset(tail: &str, now: f64, pattern: Option<&str>, fallback_zone: Option<&str>, turn_end: Option<&str>) -> WallReset {
    let none = |why: String, banner: Option<String>| WallReset { at: None, zone: None, why, banner, passed: false, stated: None };
    let ok = |at: f64, z: &str, banner: String| WallReset {
        at: Some(at), zone: Some(z.to_owned()), why: format!("resets {} ({z})", crate::pytext::epoch_ts(at)), banner: Some(banner), passed: false, stated: Some(at),
    };
    let (at_line, lines) = match wall_at(tail, pattern, turn_end) {
        Ok(v) => v,
        Err(why) => return none(format!("the seat's wall pattern is no regex ({why})"), None),
    };
    let Some(idx) = at_line else { return none("the pane tail shows no limit line".into(), None); };
    let (dated_rx, clock_rx, ztok_rx, count_rx) = (
        fleetd_infra::regex::python(DATED_RESET_RE).unwrap(),
        fleetd_infra::regex::python(RESET_CLOCK_RE).unwrap(),
        fleetd_infra::regex::python(ZONE_TOKEN_RE).unwrap(),
        fleetd_infra::regex::python(COUNTDOWN_RE).unwrap(),
    );
    // A clause is read once one matches, no `(` it opened is still open, and the next line does not open a wrapped
    // parenthesized clock/zone clause (`40 minutes` / `(at 12:01 UTC)`).
    let read = |w: &str| {
        (dated_rx.is_match(w) || clock_rx.is_match(w) || count_rx.is_match(w) || wait_in(w).is_some()) && w.matches('(').count() <= w.matches(')').count()
    };
    let mut wall = lines[idx].trim().to_owned();
    for extra in lines.iter().skip(idx + 1).take(own_wrap(&lines[idx], &lines[idx + 1..]).max(WALL_WRAP_LINES)) {
        if chrome_rule(extra) || (read(&wall) && !extra.trim_start().starts_with('(')) { break; }
        wall.push(' ');
        wall.push_str(extra.trim());
    }
    let parsed = match reset_clock(&wall, &dated_rx, &clock_rx) {
        Ok(parsed) => parsed,
        Err(why) => return none(why, Some(wall)),
    };
    let Some(ResetClock { hour, minute, mut zone, end: m_end, raw: m_raw, is_dated, is_at, date_ymd }) = parsed else {
        if let Some(read) = countdown(&count_rx, &wall, now) {
            return read;
        }
        if let Some(span) = wait_in(&wall) {
            let at = now + span as f64;
            return WallReset { at: Some(at), zone: None, why: format!("resets in {span}s, counted from this read: {}", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: false, stated: Some(at) };
        }
        return none("the limit line prints no reset clause this reader can read".into(), Some(wall));
    };
    // A clock followed by a bare `UTC`, with no parentheses (grok: `Resets at 5:00 PM UTC.`), names its own zone.
    if zone.is_none() {
        zone = ztok_rx.captures(&wall[m_end..]).and_then(|c| c.get(1)).map(|t| t.as_str().to_ascii_uppercase()).filter(|t| t == "UTC" || t == "GMT").map(|_| "UTC".to_owned());
    }
    // A dated clause names no zone the way the undated clock's does (agy: `Resets Dec 29 at 7:45 PM`): it takes the
    // setting's fallback zone, as the undated one does.
    if zone.is_none() {
        if let Some(fz) = fallback_zone.filter(|s| !s.trim().is_empty()) {
            if let Some(tok) = ztok_rx.captures(&wall[m_end..]).and_then(|c| c.get(1)) {
                return none(format!("the reset clause names an unsupported zone ({})", tok.as_str()), Some(wall));
            }
            zone = Some(fz.trim().to_owned());
        }
    }
    let Some(zname) = zone.filter(|z| !z.is_empty()) else {
        return none("the reset clause names no zone, so its instant is UNKNOWN".into(), Some(wall));
    };
    let Ok(tz) = fleetd_infra::time::Zone::load(std::path::Path::new(ZONEINFO_DIR), &zname) else {
        return none(format!("the reset clause names a zone zoneinfo cannot load ({zname})"), Some(wall));
    };
    if is_dated {
        let (now_y, _, _) = tz.date_at(now.floor() as i64);
        let Some((_, mo, d)) = date_ymd else { return none(format!("the reset clause names a day this reader cannot date ({m_raw})"), Some(wall)); };
        let best = [now_y - 1, now_y, now_y + 1].into_iter()
            .filter_map(|y| local_to_utc(&tz, y, mo, d, hour, minute))
            .min_by(|a, b| (a - now).abs().total_cmp(&(b - now).abs()));
        return match best {
            Some(at) if at > now => ok(at, &zname, wall),
            Some(at) => WallReset { at: None, zone: Some(zname.clone()), why: format!("its reset {} ({zname}) has passed", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: true, stated: Some(at) },
            None => none(format!("the reset clause names a day this reader cannot date ({m_raw})"), Some(wall)),
        };
    }
    // "resets at 4pm" stays up past its end, so it reads passed until tomorrow's is the nearer instant; "resets 4pm"
    // names the next one.
    let at = match date_ymd {
        Some((y, mo, d)) => local_to_utc(&tz, y, mo, d, hour, minute),
        None => bare_clock(&tz, hour, minute, now, if is_at { HALF_DAY_S } else { JUST_PASSED_S }),
    };
    let Some(at) = at else {
        return none(format!("the reset clause names a day that is no date ({m_raw})"), Some(wall));
    };
    if at <= now {
        WallReset { at: None, zone: Some(zname.clone()), why: format!("its reset {} ({zname}) has passed", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: true, stated: Some(at) }
    } else {
        ok(at, &zname, wall)
    }
}

/// How many trailing pane lines can hold the CURRENT wall of a CLI that prints no turn-end line (agy, grok, cursor).
pub const WALL_TAIL_LINES_DEFAULT: usize = 16;
/// The lines below a limit message's first that may be its own in any shape, an indented hint among them (`pane_reset`
/// joins as many to read its reset clause); the flush-left ones directly under it are its own however many ([`own_wrap`]).
const WALL_WRAP_LINES: usize = 2;

/// How many of `below`, the lines under a limit message's `first`, the pane wrapped off that message: each directly
/// under the last at the SAME leading-space indent as `first` and opening with a letter, digit or `(`. A CLI's newer
/// output opens with its marker or a different indent, and a blank line ends the message. A narrow pane wraps one
/// banner — flush-left (agy) or indented inside an error card (devin) — onto as many lines as it needs, so no count
/// bounds this.
fn own_wrap<S: AsRef<str>>(first: &str, below: &[S]) -> usize {
    let indent = first.bytes().take_while(|&b| b == b' ').count();
    below.iter().take_while(|l| {
        let s = l.as_ref();
        let spaces = s.bytes().take_while(|&b| b == b' ').count();
        spaces == indent
            && s[spaces..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '(')
    }).count()
}

/// Shipped wall tail lines window.
pub fn wall_tail_lines(_settings: &dyn crate::recipe::Settings) -> usize {
    WALL_TAIL_LINES_DEFAULT
}

/// A line of the CLI's own input chrome (the rule above and below its prompt box, a dialog's border): box-drawing or
/// dash characters only, or a box-drawing rule with a label drawn into it.
fn chrome_rule(line: &str) -> bool {
    let t = line.trim();
    let boxed = |c: &char| ('\u{2500}'..='\u{257F}').contains(c);
    if t.chars().count() >= 3 && t.chars().all(|c| boxed(&c) || matches!(c, '-' | '=' | '_' | ' ')) {
        return true;
    }
    t.chars().take_while(boxed).count() >= CHROME_LABEL_RUN && t.chars().last().is_some_and(|c| boxed(&c))
}

/// The box-drawing run a labelled rule opens with before its label ([`chrome_rule`]); output never starts that way.
const CHROME_LABEL_RUN: usize = 8;

/// THE CURRENT WALL REGION of a pane tail for a CLI with NO turn-end line.
pub fn wall_region(tail: &str, pattern: &str, window: usize) -> Result<String, String> {
    let rx = fleetd_infra::regex::python(pattern)?;
    let lines: Vec<String> = tail.lines().map(strip_ansi).collect();
    let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
    let Some(at) = lines[..end].iter().rposition(|l| rx.is_match(l)) else { return Err("the pane tail shows no wall".into()) };
    if end - at > window {
        return Err(format!("its newest wall line is {} lines up the pane, more than 16 lines: newer output followed it", end - at));
    }
    let below = &lines[at + 1..end];
    let newer = below[own_wrap(&lines[at], below)..].iter().take_while(|l| !chrome_rule(l)).filter(|l| !l.trim().is_empty()).count();
    if newer > WALL_WRAP_LINES {
        return Err(format!("its newest wall line is followed by {newer} lines of newer output: the seat ran past it"));
    }
    Ok(lines[at..].join("\n"))
}

/// The wall a pane states now, the one read every pane reader shares: a CLI with no turn-end line only in its current
/// region ([`wall_region`]; a region that does not cut is no wall, said), its reset by [`pane_reset`].
fn wall_read(screen: &str, pattern: Option<&str>, turn_end: Option<&str>, zone: Option<&str>, now: f64, window: usize) -> WallReset {
    let region = match (turn_end, pattern) {
        (None, Some(p)) => match wall_region(screen, p, window) {
            Ok(region) => region,
            Err(why) => return WallReset { at: None, zone: None, why, banner: None, passed: false, stated: None },
        },
        _ => screen.to_owned(),
    };
    pane_reset(&region, now, pattern, zone, turn_end)
}

pub fn tail_wall_state(tail: &str, pattern: &str, turn_end: Option<&str>, zone: Option<&str>, now: f64, window: usize) -> (&'static str, String) {
    let rx = match fleetd_infra::regex::python(pattern) {
        Ok(rx) => rx,
        Err(why) => return (crate::state::UNKNOWN, format!("the seat's wall pattern is no regex ({why})")),
    };
    let read = wall_read(tail, Some(pattern), turn_end, zone, now, window);
    match reset_of(&read) {
        Reset::NoWall if turn_end.is_some() => (crate::state::LINE_CLEAR, "its newest turn shows no wall".into()),
        Reset::NoWall => (crate::state::LINE_CLEAR, read.why),
        Reset::Dated(at) if at <= now => (crate::state::LINE_CLEAR, read.why),
        reset @ (Reset::Dated(_) | Reset::Undated { .. }) => {
            // The time the pane states goes with the words: status and availability print this reason.
            let until = match reset {
                Reset::Dated(at) if at - now < 86_400.0 => format!(" (resets {})", clock_hm(at)),
                Reset::Dated(at) => format!(" (resets {})", clock_day_hm(at)),
                _ => String::new(),
            };
            let banner = read.banner.unwrap_or_default();
            // A CLI with no turn-end line names the limit words its pattern matched, as the region read always has.
            let shown = match turn_end {
                Some(_) => banner.as_str(),
                None => rx.find(&banner).map_or(banner.as_str(), |m| m.as_str()),
            };
            (crate::state::LINE_REFUSING, format!("the pane shows: {shown}{until}"))
        }
    }
}

/// A seat's line by the wall its CLI's own store states ([`crate::opencodestore::wall`]), in [`tail_wall_state`]'s words.
pub fn own_wall_state(wall: &WallReset) -> (&'static str, String) {
    match &wall.banner {
        Some(banner) if !wall.passed => (crate::state::LINE_REFUSING, format!("its own store says: {banner}")),
        _ => (crate::state::LINE_CLEAR, wall.why.clone()),
    }
}

/// [`wall_holds_typing`] over the wall its CLI's own store states: held to its end, free after it.
pub fn own_wall_holds(wall: &WallReset) -> Option<(String, String)> {
    let banner = wall.banner.as_deref().filter(|_| !wall.passed)?;
    Some((format!("it is walled: its own store says: {banner}"), format!("pane-wall:{}", banner_digest(banner))))
}

pub fn wall_holds_typing(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn crate::recipe::Settings, screen: &str, now: f64, meter: Option<Meter<'_>>, told: Option<&str>) -> Option<(String, String)> {
    if record.get("harness").and_then(serde_json::Value::as_str) != Some(crate::recipe::VENDOR_CLI) {
        return None;
    }
    let reset = current_wall(record, settings, screen, now, None);
    let banner = reset.banner.as_deref().filter(|_| !reset.passed)?;
    let digest = banner_digest(banner);
    let told_at = told.filter(|t| t.ends_with(&format!("|{digest}"))).and_then(|t| t.split('|').nth(1)?.parse::<f64>().ok());
    // A countdown with no clock re-counts from every read, so the reset told at first sight is the one that passes. A
    // clock with no day reads as the new day's after midnight, so this banner's told reset frees it when it is earlier
    // (the rule [`WallWatcher::forget_passed`] keeps for the statement).
    let at = match (reset.zone.is_some(), reset.at, told_at) {
        (true, Some(at), told) => Some(told.map_or(at, |told| at.min(told))),
        (_, _, Some(told)) => Some(told),
        (_, Some(at), None) => Some(at),
        (_, None, None) => reset.banner.as_deref().and_then(quota_window).zip(meter).and_then(|(w, m)| m(&w)).filter(|at| at.is_finite()),
    };
    if at.is_some_and(|at| at <= now) {
        return None;
    }
    let until = at.map_or_else(|| "its reset is UNKNOWN".to_owned(), |at| format!("until its reset {}", clock_hm(at)));
    Some((format!("it is walled ({until}): {banner}"), format!("pane-wall:{digest}")))
}

/// The wall a vendor seat's pane states NOW and its reset (the one read [`WallWatcher::observe`] and
/// [`wall_holds_typing`] share): a CLI with no turn-end line only in its current region ([`wall_region`]), its reset by
/// [`pane_reset`], and a timeless quota wall's by `meter` for its window.
pub fn current_wall(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn crate::recipe::Settings, screen: &str, now: f64, meter: Option<Meter<'_>>) -> WallReset {
    let (pattern, turn_end) = (crate::recipe::wall_regex(record, settings).ok().flatten(), crate::recipe::turn_end(record));
    // A CLI with no turn-end line states only the wall in its current region: a banner newer output followed is an
    // earlier wall, never a new one.
    let zone = crate::recipe::wall_zone(record, settings).ok().flatten();
    let mut reset = wall_read(screen, pattern.as_deref(), turn_end, zone.as_deref(), now, wall_tail_lines(settings));
    if let (None, false, Some(window), Some(meter)) = (reset.at, reset.passed, reset.banner.as_deref().and_then(quota_window), meter) {
        if let Some(at) = meter(&window).filter(|at| at.is_finite() && *at > now) {
            reset.why = format!("its pane states no time; its {window} meter reads its reset {}", crate::pytext::epoch_ts(at));
            (reset.at, reset.zone) = (Some(at), Some("UTC".into()));
        }
    }
    reset
}

/// Evaluate a pane tail against the seat's wall regex, `Family::turn_end` and reset clock ([`tail_wall_state`]), the
/// same read and zone as [`current_wall`].
pub fn pane_line_state(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn crate::recipe::Settings, tail: &str, now: f64) -> (&'static str, String) {
    let pattern = match crate::recipe::wall_regex(record, settings) {
        Ok(Some(p)) => p,
        Ok(None) => return (crate::state::LINE_CLEAR, "no wall pattern configured".into()),
        Err(err) => return (crate::state::UNKNOWN, format!("wall pattern unread: {err}")),
    };
    // The zone every family's wall is read in, as [`current_wall`] reads it: one reader, one date.
    let zone = crate::recipe::wall_zone(record, settings).unwrap_or(None);
    tail_wall_state(tail, &pattern, crate::recipe::turn_end(record), zone.as_deref(), now, wall_tail_lines(settings))
}

/// A family meter's reset for a quota window (`daily`, `weekly`): the epoch it reads, or None when it reads none.
pub type Meter<'a> = &'a dyn Fn(&str) -> Option<f64>;

#[derive(Debug, Clone, Default)]
pub struct WallWatcher {
    pub notified: std::collections::BTreeMap<String, String>,
}

impl WallWatcher {
    /// One read of a vendor seat's pane: its newly stated wall, once per banner. A wall not in force forgets a passed told
    /// key ([`Self::forget_passed`]) unless that banner is still on screen, and a pane that shows the seat ran past its
    /// wall lifts it ([`Self::lift_ran_past`]). A wall that states no time but names its quota window ([`quota_window`]) takes
    /// the reset `meter` reads for that window (the family meter, `fleet creds`' reading); with no meter reading it stays
    /// UNKNOWN and is read again next pass, never dated by a guess.
    pub fn observe(&mut self, seat: &str, record: &serde_json::Map<String, serde_json::Value>, settings: &dyn crate::recipe::Settings, screen: &str, now: f64, meter: Option<Meter<'_>>) -> Option<WallReset> {
        let (pattern, turn_end) = (crate::recipe::wall_regex(record, settings).ok().flatten(), crate::recipe::turn_end(record));
        let reset = current_wall(record, settings, screen, now, meter);
        if reset.banner.is_none() && ran_past(screen, pattern.as_deref(), turn_end) {
            self.forget_passed(seat, screen, now, None);
            self.lift_ran_past(seat, now);
            return None;
        }
        self.observe_read(seat, reset, screen, now)
    }

    /// [`Self::observe`]'s once-per-banner rule over a wall already read: a pane's, or the seat's own store's.
    pub fn observe_read(&mut self, seat: &str, reset: WallReset, screen: &str, now: f64) -> Option<WallReset> {
        if reset.banner.is_none() || reset.passed {
            self.forget_passed(seat, screen, now, reset.banner.as_deref());
            return None;
        }
        let digest = banner_digest(reset.banner.as_deref().unwrap_or(""));
        if self.notified.get(seat).is_some_and(|v| v.ends_with(&format!("|{digest}"))) { return None; }
        let at = reset.at?;
        self.notified.insert(seat.to_owned(), format!("{}|{}|{digest}", now as i64, at as i64));
        Some(reset)
    }

    pub fn forget_passed(&mut self, seat: &str, screen: &str, now: f64, shown: Option<&str>) {
        let Some(told) = self.notified.get(seat) else { return };
        let parts: Vec<&str> = told.split('|').collect();
        if parts.len() < 3 || screen.trim().is_empty() || shown.is_some_and(|b| parts[parts.len() - 1] == banner_digest(b)) {
            return;
        }
        if parts[1].parse::<i64>().is_ok_and(|ts| ts <= now as i64) {
            self.notified.remove(seat);
        }
    }

    pub fn lift_ran_past(&mut self, seat: &str, now: f64) -> bool {
        let ahead = self.notified.get(seat).and_then(|told| told.split('|').nth(1)?.parse::<i64>().ok()).is_some_and(|at| at as f64 > now);
        ahead && self.notified.remove(seat).is_some()
    }
}

fn banner_digest(banner: &str) -> String {
    fleetd_infra::crypto::sha256_hex(banner.as_bytes())[..16].to_owned()
}


#[cfg(test)]
mod v1_tests {
    use super::*;

    /// seathealthread.py _Api.add: `row.get("v") != proxyusage.V`, Python's equality, so 1.0 and true are version 1.
    #[test]
    fn a_request_row_whose_version_is_a_float_one_is_kept() {
        for (v, kept) in [(serde_json::json!(1), true), (serde_json::json!(1.0), true), (serde_json::json!(true), true), (serde_json::json!("1"), false)] {
            let mut api = ApiState::new(3600.0);
            api.add(&serde_json::json!({"kind": "request", "v": v, "at": 100.0, "seat": "s1"}));
            assert_eq!(api.seats.contains_key("s1"), kept, "v {v}");
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn a_seat_the_vendor_calls_empty_says_so_and_is_offered_no_continue() {
        let read = |message: &str, code: &str| {
            let mut state = ApiState::new(3600.0);
            for i in 0..3 {
                let body = serde_json::json!({"error": {"message": message, "type": "insufficient_quota", "code": code}, "sequence_number": 2});
                state.add(&serde_json::json!({"kind": "request", "v": 1, "at": 100.0 + i as f64, "seat": "s1", "failed": true,
                                              "fail": {"status_code": 502, "body": body.to_string()}}));
            }
            ledger_reading("s1", 110.0, LedgerInput { state: &state, why: None, main: MainBinding::Unbound, settings: &ApiSettings::default(),
                                                      provider_from_record: None, posted_epoch: None })
        };
        let empty = read("You have no credits remaining.", "credit_balance_exhausted");
        assert!(empty.reading.is_unwell() && empty.text.starts_with("its credit is empty: "), "{}", empty.text);
        assert!(!read("upstream error", "server_error").text.contains("credit is empty"));
        let ending = serde_json::json!({"at": 100.0, "error": "server_error", "text": "API Error: 502 You have no credits remaining. Add credits to continue"});
        assert_eq!(ending_remedy(&ending).1, None, "no continue can pass");
        let quiet = turn_reading(9000.0, ApiReading::healthy(0, ApiRun::default()), Some(&ending), None, None, None, &ApiSettings::default(), None);
        assert!(quiet.text.starts_with("its credit is empty: "), "{}", quiet.text);
    }

    #[test]
    fn wait_in_handles_overflowing_reset_durations_without_panicking() {
        assert_eq!(wait_in("resets in 999999999999999d"), None);
        assert_eq!(wait_in("resets in 9223372036854775807s 1s"), None);
        assert_eq!(wait_in("resets in 2h 30m"), Some(9000));
    }
}

#[cfg(test)]
mod prompt_block_tests {
    use super::*;

    /// The table rows the sensor reads: grok's allow-once row, named only — a permission is a person's decision,
    /// so the row carries no answer and nothing in this path can type one.
    fn rows() -> Vec<crate::cliprompt::Prompt> {
        ["Yes, proceed"].iter().filter_map(|r| crate::cliprompt::Prompt::parse(r)).collect()
    }

    /// The shipped `seats.vendor_cli_idle_marker` words.
    fn idle_words() -> Vec<String> {
        serde_json::from_value(crate::duty::shipped_defaults()[crate::cliprompt::IDLE_KEY].clone()).unwrap()
    }

    /// A Devin seat's pane settings: the shipped chrome and Devin's shipped empty-prompt marker.
    fn pane_settings() -> PaneSettings {
        PaneSettings {
            pane_every_s: 0.0, pane_min_s: 600.0, prompts: rows(), prompt_stall_s: 300.0, prompt_repeat_s: 900.0, page_still_s: 600.0, chrome: PaneChrome::default(),
            idle: crate::cliprompt::markers_for(&idle_words(), Some("devin")), min_cols: MIN_COLS_DEFAULT, account: None, agy_signin: false, vendor_cli: false,
        }
    }

    fn read(watch: &mut PaneWatch, tail: &str, at: f64, settings: &PaneSettings) -> PaneRecord {
        let tail = tail.to_owned();
        let mut look = || (Some(tail.clone()), None);
        let mut owed = || (Some(true), None);
        pane_reading(watch, "grok-seat", at, settings, &mut look, &mut owed, None, None)
    }

    fn read_answer(watch: &mut PaneWatch, tail: &str, at: f64, settings: &PaneSettings, answer: AnswerFn<'_>) -> PaneRecord {
        let tail = tail.to_owned();
        let mut look = || (Some(tail.clone()), None);
        let mut owed = || (Some(true), None);
        pane_reading(watch, "grok-seat", at, settings, &mut look, &mut owed, Some(answer), None)
    }

    /// TOOTH: the captured grok permission screen, held still, reads blocked at the CLI's own question once `prompt_stall_s` has passed — confirmed by one fresh re-read, the question named in the reading — while a composer, a working screen and transcript prose never read blocked.
    #[test]
    fn a_permission_prompt_screen_reads_blocked_and_a_working_screen_does_not() {
        let grok = crate::cliprompt::GROK_PERMISSION;
        let settings = pane_settings();
        let mut watch = PaneWatch::default();
        let first = read(&mut watch, grok, 1000.0, &settings);
        assert_eq!(first.firing, Some(false), "the question's first look starts the stretch, it does not yet fire: {first:?}");
        assert!(first.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt") && r.contains("Yes, proceed")),
            "even before it fires the reading names the question: {first:?}");
        assert!(first.reading.as_deref().is_some_and(|r| r.contains("a person answers it")),
            "the named-only row says a person answers it; nothing here types: {first:?}");
        let early = read(&mut watch, grok, 1100.0, &settings);
        assert_eq!(early.firing, Some(false), "inside prompt_stall_s the stretch does not fire: {early:?}");
        let past = read(&mut watch, grok, 1301.0, &settings);
        assert_eq!(past.firing, Some(true), "the question held past prompt_stall_s fires after the confirming re-read: {past:?}");
        assert_eq!(past.since, Some(1000.0), "the episode opened at the first look: {past:?}");
        assert!(past.reading.as_deref().is_some_and(|r| r.starts_with("blocked at a CLI prompt")), "the page's words: {past:?}");

        // The working screens: a composer (the fleet-typed prompt), a spinner, and transcript prose that starts with
        // the row's own words are none of them the menu.
        for (screen, why) in [
            ("work output\n\u{276f} \n", "a composer"),
            ("writing code\n\u{273b} Pondering\u{2026} (4m 32s \u{b7} \u{2193} 114.0k tokens)\n", "a spinner"),
            ("Yes, proceed with the migration, then rebase\n", "prose starting with the row's words"),
        ] {
            let mut watch = PaneWatch::default();
            let settings = pane_settings();
            let got = read(&mut watch, screen, 1000.0, &settings);
            let is_blocked = got.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt"));
            assert!(!is_blocked, "{why} never reads blocked: {got:?}");
            let late = read(&mut watch, screen, 2000.0, &settings);
            assert!(!late.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt")), "{why} stays not-blocked: {late:?}");
        }

        // An ANSWERED menu: its rows still sit in the scrollback window while the spinner runs underneath — the pane
        // is working, not blocked, so the question behind it is not read.
        let answered = format!("{grok}\u{273b} Pondering\u{2026} (4m 32s \u{b7} \u{2193} 114.0k tokens)\n");
        let mut watch = PaneWatch::default();
        let got = read(&mut watch, &answered, 1000.0, &settings);
        assert!(!got.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt")),
            "a menu remnant behind a live spinner is the pane working, not blocked: {got:?}");
    }

    /// TOOTH (the SHIPPED seats.blocking_prompts): an unapproved start's pane at a folder-trust page (both wordings) or the
    /// bypass-permissions warning reads blocked and fires after prompt_stall_s, and the typer the sensor would answer
    /// through is never called: no key is sent from the shipped defaults.
    #[test]
    fn shipped_trust_and_bypass_pages_read_blocked_and_never_reach_the_typer() {
        const BYPASS: &str = "WARNING: Claude Code running in Bypass Permissions mode\n\n \u{276f} 1. No, exit\n   2. Yes, I accept\n\n enter to confirm \u{b7} esc to cancel\n";
        let doc: serde_json::Value = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))).unwrap();
        let shipped: Vec<crate::cliprompt::Prompt> = doc["keys"][crate::cliprompt::KEY]["default"].as_array().unwrap().iter()
            .filter_map(|r| r.as_str()).filter_map(crate::cliprompt::Prompt::parse).collect();
        assert!(shipped.len() > 8, "the shipped table was read: {}", shipped.len());
        for (page, said) in [
            (crate::cliprompt::tests::CLAUDE_TRUST, "Quick safety check"),
            (crate::cliprompt::tests::CLAUDE_TRUST_NARROW, "Quick safety check"),
            ("\u{2502} Do you trust the files in this folder? \u{2502}\n", "Do you trust the files"),
            (BYPASS, "Bypass Permissions mode"),
        ] {
            let settings = PaneSettings { prompts: shipped.clone(), ..pane_settings() };
            let typed = std::cell::Cell::new(0);
            let mut answer = |_: &str, _: &crate::cliprompt::Prompt| { typed.set(typed.get() + 1); Ok(String::new()) };
            let mut watch = PaneWatch::default();
            let first = read_answer(&mut watch, page, 1000.0, &settings, &mut answer);
            assert!(first.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt") && r.contains(said)), "{said}: {first:?}");
            let past = read_answer(&mut watch, page, 1000.0 + settings.prompt_stall_s + 1.0, &settings, &mut answer);
            assert_eq!(past.firing, Some(true), "{said}: held past prompt_stall_s it pages: {past:?}");
            assert_eq!(typed.get(), 0, "{said}: the sensor never typed");
        }
    }

    /// TOOTH: a quiet pane with nothing owed to the seat is not even read (the owed-first order), and an empty table
    /// reads the same screen frozen, never blocked.
    #[test]
    fn nothing_owed_or_no_table_never_reads_blocked() {
        let grok = crate::cliprompt::GROK_PERMISSION;
        let mut watch = PaneWatch::default();
        let settings = pane_settings();
        let tail = grok.to_owned();
        let mut look = || (Some(tail.clone()), None);
        let mut owed = || (Some(false), None);
        let got = pane_reading(&mut watch, "grok-seat", 1000.0, &settings, &mut look, &mut owed, None, None);
        assert_eq!(got.reading.as_deref(), Some("no rows are owed to it"), "{got:?}");
        let bare = PaneSettings { prompts: Vec::new(), ..settings };
        let mut watch = PaneWatch::default();
        let first = read(&mut watch, grok, 1000.0, &bare);
        assert!(!first.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt")),
            "an empty table is the rollback: nothing reads blocked: {first:?}");
    }

    const DEVIN_TITLE: &str = "──────── Rearm fleet seat, check inbox and tasks… ─";
    const DEVIN_EDGE: &str = "───────────────────────────────────────────────────";
    const DEVIN_BAR: &str = "SWE-2.1 Medium · bypass · 176 subagents ↓  ctrl+o …";

    /// TOOTH: the CLI's status bar under its input box is chrome, as the box edge is, so the composer row above it
    /// decides. Idle and working read healthy; a tail that is only the bar and edges, or a `❭` row no box edge closes
    /// (a past turn's echo), still reads frozen.
    #[test]
    fn a_cli_status_bar_under_the_input_box_is_chrome_and_the_composer_decides() {
        let shipped = crate::duty::shipped_defaults()[fleetd_bones::seat_passes::PANE_CHROME_KEY].clone();
        assert_eq!(shipped, serde_json::json!(fleetd_bones::seat_passes::PANE_CHROME_SHIPPED), "the catalog ships the bars the reader's default holds");
        let unset = PaneSettings { chrome: PaneChrome::new(&[] as &[&str]), idle: Vec::new(), ..pane_settings() };
        let idle_unset = format!("{DEVIN_TITLE}\n❭ Ask Devin to build features, fix bugs, or work …\n{DEVIN_EDGE}\n{DEVIN_BAR}\n");
        assert!(pane_mark(&idle_unset, &unset).is_some_and(|(k, _)| k == "frozen"), "an empty seats.pane_chrome_patterns is the rollback: the bar decides again");
        let idle = format!("● …/some/worktree/path\n{DEVIN_TITLE}\n❭ Ask Devin to build features, fix bugs, or work …\n{DEVIN_EDGE}\n{DEVIN_BAR}\n");
        assert_eq!(pane_mark(&idle, &pane_settings()), None, "a Devin pane between turns at its composer is healthy");
        let working = format!("⠀⣠ Running tools · 50s (esc twice to interrupt)\n{DEVIN_TITLE}\n❭ Guide Devin while it works\n{DEVIN_EDGE}\n{DEVIN_BAR}\n");
        let busy = pane_mark(&working, &pane_settings());
        assert!(busy.is_none() || busy.as_ref().is_some_and(|(k, _)| k == "busy"), "a working Devin pane reads busy or healthy: {busy:?}");
        // The rate-limit banner is no pane error screen (Devin's walls are duty 2's wall reader's, seats.vendor_cli_limit_regex),
        // so above the same composer it reads as the composer does.
        let limited = format!("     for higher limits, or switch to a different\n     model. Your limit will reset in 57 seconds (at\n     07:56 UTC). Send a message to retry\n{DEVIN_TITLE}\n❭ Ask Devin to build features, fix bugs, or work …\n{DEVIN_EDGE}\n{DEVIN_BAR}\n");
        assert!(error_screen("     model. Your limit will reset in 57 seconds (at").is_none(), "the banner is no error screen");
        assert_eq!(pane_mark(&limited, &pane_settings()), None, "the composer under the banner decides");
        let bare = format!("{DEVIN_EDGE}\n{DEVIN_BAR}\n");
        assert!(pane_mark(&bare, &pane_settings()).is_some_and(|(k, _)| k == "frozen"), "only the bar and an edge is still frozen");
        let echo = format!("❭ continue\n{DEVIN_BAR}\n");
        assert!(pane_mark(&echo, &pane_settings()).is_some_and(|(k, w)| k == "frozen" && w.contains("❭ continue")), "a `❭` row no box edge closes is not the composer");
        // Claude Code's own tails read as before: its composer, and a frozen row above its status line.
        assert_eq!(pane_mark("work output\n\u{276f} \n⏵⏵ bypass permissions on · 2 shells", &pane_settings()), None);
        assert!(pane_mark("just sitting here", &pane_settings()).is_some_and(|(k, _)| k == "frozen"));
    }

    const DEVIN_IDLE_1219: &str = concat!(
        " ● ~/dev/example/worktrees/seats/devin-seat\n",
        "────────────────────────── Initialize fleet seat and report reposi… ─\n",
        "❭ Ask Devin to build features, fix bugs, or work on your code\n",
        "──────────────────────────────────────────────────────────────────────\n",
        "SWE-2 Flash High · bypass                                  ctrl+o to expand edits\n",
    );
    /// The same pane mid-turn: Devin's composer reads `❭ Guide Devin while it works`, never its empty prompt.
    const DEVIN_TURN_1219: &str = concat!(
        " ● Reading shell 3b3c33\n",
        "⠋⠀ Thinking · 12s (esc twice to interrupt)\n",
        "──────────────────────────────────────────────────────────────────────\n",
        "❭ Guide Devin while it works\n",
        "──────────────────────────────────────────────────────────────────────\n",
        "SWE-2 Flash High · bypass                                  ctrl+o to expand edits\n",
    );
    /// A pane whose last row above the bar is no prompt at all: still frozen.
    const DEVIN_STALE_1219: &str = "some output that stopped\nSWE-2 Flash High · bypass                                  ctrl+o to expand edits\n";

    /// TOOTH. Its bar had one `·` and no subagents count, so no seats.pane_chrome_patterns row matched it and the bar
    /// was the row the reader found. A pane whose bottom rows show its CLI's empty prompt
    /// (seats.vendor_cli_idle_marker, read by crate::cliprompt::at_idle_prompt, the turn reader's own) is between turns
    /// whatever bar the CLI draws under it; a turn in flight never reads as that prompt, and a pane with no prompt is
    /// frozen.
    #[test]
    fn a_devin_pane_at_its_empty_prompt_reads_between_turns_whatever_bar_is_under_it() {
        let devin = crate::cliprompt::markers_for(&idle_words(), Some("devin"));
        assert!(crate::cliprompt::at_idle_prompt(DEVIN_IDLE_1219, &devin, PaneChrome::shipped()).is_some(), "the shared reader sees the empty prompt: {devin:?}");
        assert_eq!(pane_mark(DEVIN_IDLE_1219, &pane_settings()), None, "a Devin pane at its empty prompt is between turns");
        assert!(crate::cliprompt::at_idle_prompt(DEVIN_TURN_1219, &devin, PaneChrome::shipped()).is_none(), "a turn in flight is not the empty prompt");
        let turn = pane_mark(DEVIN_TURN_1219, &pane_settings());
        assert!(turn.as_ref().is_none_or(|(k, _)| k == "busy"), "a working Devin pane reads busy or healthy, never frozen: {turn:?}");
        assert!(pane_mark(DEVIN_STALE_1219, &pane_settings()).is_some_and(|(k, w)| k == "frozen" && w.contains("some output that stopped")),
            "a pane with no prompt above its bar is still frozen");
        // The class: at the empty prompt the bar's shape no longer decides.
        let unset = PaneSettings { chrome: PaneChrome::new(&[] as &[&str]), ..pane_settings() };
        assert_eq!(pane_mark(DEVIN_IDLE_1219, &unset), None, "the empty prompt decides, whatever bar is under it");
        let neither = PaneSettings { idle: Vec::new(), ..unset };
        assert!(pane_mark(DEVIN_IDLE_1219, &neither).is_some_and(|(k, _)| k == "frozen"), "no marker and no chrome: the bar is the row found");
        // Another CLI's seat is read against its own word only: Devin's prompt on a grok seat's pane is no grok prompt.
        assert!(crate::cliprompt::markers_for(&idle_words(), Some("grok")).iter().all(|m| !m.contains("Ask Devin")));

        let pi_rec: serde_json::Map<String, serde_json::Value> = serde_json::from_value(serde_json::json!({
            "harness": "vendor-cli",
            "family": "anthropic-api-opus",
            "agent_cmd": "env FLEET_MODEL_FAMILY=anthropic-api-opus python3 -I /opt/pi-local/pi_local.py seat --pi /usr/local/bin/pi /opt/pi-local/recipes/seat.json /tmp/demo-pi/pi"
        })).unwrap();
        let pi_cli = crate::recipe::program_row(&pi_rec).map(|f| f.cli.unwrap_or(f.name));
        assert_eq!(pi_cli, Some("pi"), "a pi_local vendor-cli record resolves to the pi program row");
        // Keyed merge: a host settings.json overriding only agy/antigravity still inherits shipped pi=.
        let mut host_map: serde_json::Map<String, serde_json::Value> = serde_json::from_value(serde_json::json!({
            "seats.vendor_cli_idle_marker": ["agy=\\? for shortcuts\\Z", "antigravity=\\? for shortcuts\\Z"]
        })).unwrap();
        fleetd_infra::settings_keyed::merge_shipped(&mut host_map, fleetd_infra::settings_read::shipped_fleet_json());
        let merged_words: Vec<String> = serde_json::from_value(host_map[crate::cliprompt::IDLE_KEY].clone()).unwrap();
        let pi = crate::cliprompt::markers_for(&merged_words, pi_cli);
        assert!(!pi.is_empty(), "pi must ship a seats.vendor_cli_idle_marker word and survive keyed host overrides");
        let shipped_prompts: Vec<crate::cliprompt::Prompt> = crate::duty::shipped_defaults()[crate::cliprompt::KEY]
            .as_array().unwrap().iter().filter_map(|v| crate::cliprompt::Prompt::parse(v.as_str()?)).collect();
        let pi_settings = PaneSettings { idle: pi.clone(), prompts: shipped_prompts, ..pane_settings() };
        let rule = "─".repeat(80);
        let api_400 = r#" Error: 400 {"type":"error","error":{"type":"invalid_request_error","message":"credit balance too low"}}"#;
        let pi_idle_after_400 = format!(
            "{api_400}\n\
             Auto-compaction failed: Summarization failed: 400\n\
             {rule}\n\n{rule}\n\
             ~/work/demo/demo-pi (detached)\n\
             ↑581k ↓350k R32M W1.8M $29.845 15.3%/1.0M (auto)                 claude-opus-5-6 • medium\n"
        );
        let pi_idle_local = format!(
            "{rule}\n\n{rule}\n\
             ~/work/demo/demo-local (detached)\n\
             ↑5.9M ↓1.7M R394M CH99.1% 51.7%/164k (auto)                      qwen4-35b-a3b • high\n"
        );
        let pi_idle_fresh = format!("{rule}\n\n{rule}\n~/work/demo (main)\n0.0%/1.0M (auto)                                                 claude-opus-5-6 • medium\n");
        let pi_idle_sub = format!("{rule}\n\n{rule}\n~/work/demo (main)\n$0.000 (sub) 0.0%/1.0M (auto)                                    claude-opus-5-6 • medium\n");
        let pi_idle_post_compact = format!("{rule}\n\n{rule}\n/srv/demo\n?/1.0M (auto)                                                    claude-opus-5-6 • medium\n");
        let pi_idle_narrow = format!("{}\n\n{}\n~/work/demo\n↑2.1M ↓1.6M R84M W9.2M CH99.6% $102.700 ...\n", "─".repeat(48), "─".repeat(48));
        for (name, pane) in [
            ("after-400", &pi_idle_after_400),
            ("local", &pi_idle_local),
            ("fresh", &pi_idle_fresh),
            ("fresh-sub", &pi_idle_sub),
            ("post-compact", &pi_idle_post_compact),
            ("narrow-stats", &pi_idle_narrow),
        ] {
            assert!(crate::cliprompt::at_idle_prompt(pane, &pi, PaneChrome::shipped()).is_some(), "pi idle ({name}) must match at_idle_prompt");
            assert_eq!(pane_mark(pane, &pi_settings), None, "pi idle ({name}) must not be marked broken");
        }
        // Negative teeth: working, compacting, draft, trust dialog with footer, blocking question, bare error, shell.
        let pi_working = format!("── ⠋ Working {}\n\n{rule}\n~/work/demo (detached)\n↑581k ↓350k 15.3%/1.0M (auto)  claude-opus-5-6 • medium\n", "─".repeat(67));
        let pi_compacting = format!("── ⠋ Auto-compacting... (escape to cancel) {}\n\n{rule}\n~/work/demo (detached)\n↑581k ↓350k 95.1%/1.0M (auto)  claude-opus-5-6 • medium\n", "─".repeat(37));
        let pi_draft = format!("{rule}\nhalf typed reply\n{rule}\n~/work/demo (detached)\n↑581k ↓350k 15.3%/1.0M (auto)  claude-opus-5-6 • medium\n");
        let pi_trust = format!("{rule}\n Project trust\n /srv/demo\n > Trust /srv/demo\n   Do not trust\n ↑↓ navigate  enter save  esc cancel\n{rule}\n~/work/demo (detached)\n0.0%/1.0M (auto)  claude-opus-5-6 • medium\n");
        let pi_question = format!("{rule}\n Do you trust the files in this folder?\n ❯ 1. Yes, proceed\n   2. No, exit\n{rule}\n~/work/demo (detached)\n0.0%/1.0M (auto)  claude-opus-5-6 • medium\n");
        for (name, pane) in [("working", &pi_working), ("compacting", &pi_compacting), ("draft", &pi_draft), ("trust", &pi_trust), ("question", &pi_question)] {
            assert!(crate::cliprompt::at_idle_prompt(pane, &pi, PaneChrome::shipped()).is_none(), "pi {name} must NOT match at_idle_prompt");
        }
        assert!(pane_mark(&pi_trust, &pi_settings).is_some(), "pi trust dialog must still be named");
        assert!(pane_mark(&pi_question, &pi_settings).is_some_and(|(k, _)| k == "prompt"), "pi blocking question must still be named prompt");
        assert!(pane_mark("API Error: 500 internal_server_error\n", &pi_settings).is_some_and(|(k, _)| k == "error"), "bare API error must still be named error");
        assert!(pane_mark("user@host:~/work/demo$ \n", &pi_settings).is_some_and(|(k, _)| k == "error"), "shell prompt must still be named error");
        // No widening for other CLIs.
        assert!(crate::cliprompt::at_idle_prompt(&pi_idle_after_400, &devin, PaneChrome::shipped()).is_none(), "devin must not inherit pi's idle rule");
    }

    const DEVIN_NARROW_1222: &str = concat!(
        " ● ~/work/demo/seat…\n",
        "─ Review assigned… ─\n",
        "❭ Ask Devin to bui…\n",
        "────────────────────\n",
        "SWE-2 Flash High ·\n",
        "bypass · 96\n",
        "subagents ↓\n",
    );
    /// The same pane drawn 10 columns wide (synthetic, from the 20-column read): the prompt is cut inside Devin's own word.
    const DEVIN_NARROWER: &str = "● ~/dev/…\n─ Revi… ─\n❭ Ask De…\n──────────\nSWE-2\nFlash\nHigh ·\nbypass ·\n96\nsubagents\n↓\n";
    // danger: refusal: a relaunch advised for a live seat cuts its context and its helpers.
    /// TOOTH: a screen caught with the rule Claude Code writes a session's name into as its deciding row was called
    /// "shows no prompt". That bar is the top of the input box: the prompt is not yet drawn under it, so the look says
    /// nothing. A shell under it, and a still pane with no such bar, are still told.
    #[test]
    fn a_named_bar_is_the_box_not_yet_drawn_and_a_dead_pane_is_still_told() {
        let bar = format!("{} lead-claude-next \u{2282}(\u{25dc}\u{25d2}\u{25dd})\u{2283} \u{2500}", "\u{2500}".repeat(60));
        let kind = |tail: String| pane_mark(&tail, &pane_settings()).map(|(kind, _)| kind);
        for tail in [format!("work output\n{bar}\n"), format!("{bar}\n")] {
            let read = kind(tail.clone());
            assert!(read.as_deref().is_none_or(|k| k == "undrawn"), "{read:?}: {tail}");
            let looks = still_looks(&tail, &pane_settings());
            assert_eq!(looks[0].firing, Some(false), "one look at a half-drawn box says nothing: {tail}");
            assert!(looks.iter().any(|r| r.firing == Some(true)), "one that stands the whole stretch is told: {tail}");
        }
        assert_eq!(kind(format!("{bar}\nuser@host:~$ \n")).as_deref(), Some("error"), "a shell under the bar: the CLI is gone");
        assert_eq!(kind("work output\nsome output that stopped\n".to_owned()).as_deref(), Some("frozen"), "no bar: still told");
    }

    /// A 20-column pane whose screen shows no prompt row at all: what it is doing cannot be read off a screen this narrow.
    const NARROW_NO_PROMPT: &str = "─ Review assigned… ─\nsome output that st\nopped here\n────────────────────\nSWE-2 Flash High ·\nbypass\n";

    /// Thirty minutes of looks, one a minute, at a still pane showing `tail`, a row owed: every reading.
    fn still_looks(tail: &str, settings: &PaneSettings) -> Vec<PaneRecord> {
        let mut watch = PaneWatch::default();
        (0..=30).map(|i| {
            let mut look = || (Some(tail.to_owned()), None);
            let mut owed = || (Some(true), None);
            pane_reading(&mut watch, "devin-seat", 1000.0 + 60.0 * f64::from(i), settings, &mut look, &mut owed, None, None)
        }).collect()
    }

    /// TOOTH. The empty-prompt reader counted its bottom four rows and the wrapped bar filled them, so the composer row
    /// was never looked at and the bar's last fragment was the row found. A prompt cut at the pane's edge is the
    /// prompt; a pane too narrow to show one reads UNKNOWN (too narrow to read), never broken; a narrow pane whose own
    /// rows show an error or a shell still reads broken.
    #[test]
    fn a_narrow_pane_at_its_cut_prompt_is_between_turns_and_one_too_narrow_to_read_is_never_broken() {
        let devin = crate::cliprompt::markers_for(&idle_words(), Some("devin"));
        for (name, pane) in [("20 columns", DEVIN_NARROW_1222), ("10 columns", DEVIN_NARROWER)] {
            assert!(crate::cliprompt::at_idle_prompt(pane, &devin, PaneChrome::shipped()).is_some(), "{name}: the shared empty-prompt reader (turn and pane) sees the cut prompt");
            assert_eq!(pane_mark(pane, &pane_settings()), None, "{name}: a Devin pane at its cut prompt is between turns");
            let read = still_looks(pane, &pane_settings());
            assert!(read.iter().all(|r| r.firing == Some(false)), "{name}: never paged, never unread: {read:?}");
        }
        let read = still_looks(NARROW_NO_PROMPT, &pane_settings());
        assert!(read.iter().all(|r| r.firing != Some(true)), "a pane too narrow to read is never paged broken: {read:?}");
        assert!(read.iter().all(|r| r.firing.is_none() && r.why.as_deref().is_some_and(|w| w.contains("too narrow to read"))),
            "a pane too narrow to read reads UNKNOWN and says why: {read:?}");
        // The evidence that does not need the prompt row still reads at any width: an error screen, a shell where the CLI was.
        for (name, pane) in [("api error", "────────────────────\nAPI Error: 500 {\"ty…\n"), ("shell", "────────────────────\nop@box:~/dev$ \n")] {
            let read = still_looks(pane, &pane_settings());
            assert_eq!(read[0].firing, Some(true), "{name}: a narrow pane's own error still pages at once: {read:?}");
        }
        // A wide pane with no prompt is read as it was: frozen, paged past pane_min_s (10 min).
        let wide = format!("{}\nsome output that stopped\n{}\n", "─".repeat(80), "─".repeat(80));
        assert!(still_looks(&wide, &pane_settings()).iter().any(|r| r.firing == Some(true) && r.reading.as_deref().is_some_and(|w| w.contains("its pane shows no prompt"))));
    }

    /// TOOTH: a working seat's pane tail is a spinner line, the composer `❯`, then the input box's bottom edge — and the box edge is the last non-empty row, so `pane_status` fell back to `lines.last()` and the seat paged as frozen with no prompt while it was taking turns.
    #[test]
    fn a_pane_ending_at_the_input_box_edge_is_judged_by_the_row_found_not_the_edge() {
        let spinner = "\u{273b} Pondering\u{2026} (4m 32s \u{b7} \u{2193} 114.0k tokens)";
        let edge = "─".repeat(40);
        let tail = format!("{spinner}\n\u{276f}\n{edge}");
        assert!(is_composer("\u{276f}"), "the composer row itself");
        let mark = pane_mark(&tail, &pane_settings());
        assert!(mark.is_none(), "the pane ends at its composer with the input box edge under it, so it is healthy: {mark:?}");
        // The same tail WITHOUT the composer — genuinely frozen — still pages: the edge is chrome, not the cure.
        let frozen_tail = format!("{edge}\n{edge}");
        let frozen = pane_mark(&frozen_tail, &pane_settings());
        assert!(frozen.is_some(), "a pane that is only the input box edge is still frozen: {frozen:?}");
        // A frozen row ABOVE a real spinner is still busy — the fallback must not resurrect a stale last row.
        let busy_tail = format!("Error: something broke\n{spinner}\n\u{276f}\n{edge}");
        let busy = pane_mark(&busy_tail, &pane_settings());
        assert!(busy.is_none() || busy.as_ref().is_some_and(|(k, _)| k == "busy"),
            "the spinner under the composer reads busy or healthy, never frozen: {busy:?}");
    }

    #[test]
    fn an_answered_prompt_is_typed_once_per_appearance_and_a_named_row_never() {
        let grok = crate::cliprompt::GROK_PERMISSION;
        let answered = crate::cliprompt::Prompt::parse("Run a command… => 1").unwrap();
        let named = crate::cliprompt::Prompt::parse("Yes, proceed").unwrap();
        assert!(answered.answer.is_some() && named.answer.is_none(), "the fixture rows: {answered:?} {named:?}");
        let settings = PaneSettings {
            pane_every_s: 0.0, pane_min_s: 600.0,
            prompts: vec![answered, named.clone()], prompt_stall_s: 300.0, prompt_repeat_s: 900.0, page_still_s: 600.0, chrome: PaneChrome::default(), idle: Vec::new(), min_cols: MIN_COLS_DEFAULT, account: None, agy_signin: false, vendor_cli: false,
        };
        let typed = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let log = typed.clone();
        let mut answer = move |seat: &str, prompt: &crate::cliprompt::Prompt| -> Result<String, String> {
            log.borrow_mut().push(format!("{seat}:{}", prompt.spelled));
            Ok(format!("its answer `{}` was typed", prompt.spelled))
        };
        let mut watch = PaneWatch::default();
        let first = read_answer(&mut watch, grok, 1000.0, &settings, &mut answer);
        assert_eq!(typed.borrow().as_slice(), ["grok-seat:1"], "the answered row's keys go to the gated typer once: {first:?}");
        assert!(first.reading.as_deref().is_some_and(|r| r.contains("was typed")), "the reading says what was typed: {first:?}");

        // The SAME dialog appearance standing on the next look is never typed twice.
        let second = read_answer(&mut watch, grok, 1100.0, &settings, &mut answer);
        assert_eq!(typed.borrow().len(), 1, "one try per dialog appearance: {second:?}");
        assert!(second.reading.as_deref().is_some_and(|r| r.contains("was typed")), "{second:?}");

        // The dialog leaves (the pane works) and the SAME question comes back inside the repeat window: it reads
        // Blocked and pages, and the keys are not typed again.
        let gone = read_answer(&mut watch, "work output\n\u{276f} \n", 1200.0, &settings, &mut answer);
        assert!(!gone.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt")), "a working pane is not blocked: {gone:?}");
        let back = read_answer(&mut watch, grok, 1300.0, &settings, &mut answer);
        assert_eq!(typed.borrow().len(), 1, "inside the repeat window the same question is not re-typed: {back:?}");
        assert!(back.reading.as_deref().is_some_and(|r| r.contains("is not typed again within") && !r.contains("blocking_prompt_repeat_s")),
            "the reading names the repeat bound: {back:?}");

        // Past the window the reappearance is a fresh dialog: the answer may be typed again.
        let later = read_answer(&mut watch, grok, 2000.0, &settings, &mut answer);
        assert_eq!(typed.borrow().len(), 2, "past the repeat window the answer may be typed again: {later:?}");

        // A NAMED-ONLY row never gets keys, even with the typer bound: it reads blocked and pages for a person.
        let named_only = PaneSettings { prompts: vec![named], ..settings };
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let count = calls.clone();
        let mut never = move |_: &str, _: &crate::cliprompt::Prompt| -> Result<String, String> {
            count.set(count.get() + 1);
            Ok("typed".to_owned())
        };
        let mut watch = PaneWatch::default();
        let _ = read_answer(&mut watch, grok, 1000.0, &named_only, &mut never);
        let fired = read_answer(&mut watch, grok, 1400.0, &named_only, &mut never);
        assert_eq!(calls.get(), 0, "a row with no `=>` never gets keys: {fired:?}");
        assert!(fired.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt")),
            "the named-only dialog still reads blocked and pages: {fired:?}");
    }

    // danger: stuck: a seat stands in its helper's page for good, or Esc goes into a pane whose turn still runs and ends it.
    /// Esc goes to a helper's page once, after the same screen stood page_still_s, with no turn running by the seat's hooks; one
    /// that did not bring the input box back is never tried again on that stand, and the reading fires with why.
    #[test]
    fn a_helpers_page_gets_esc_once_after_it_stood_still_and_none_while_a_turn_runs() {
        use crate::cliprompt::tests::HelperPane;
        struct Keys(serde_json::Value);
        impl crate::host::Settings for Keys {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> { if key == crate::cliprompt::KEY { Ok(self.0.clone()) } else { Err(key.to_owned()) } }
        }
        let prompts = crate::cliprompt::table(&Keys(serde_json::json!(["Yes, proceed"])));
        let settings = PaneSettings { prompts, ..pane_settings() };
        let page = HelperPane::finished();
        let run = |screens: &dyn Fn(f64) -> String, running: bool, result: Result<String, String>| {
            let typed = std::cell::RefCell::new(Vec::new());
            let (mut watch, mut last, mut fired) = (PaneWatch::default(), PaneRecord::default(), 0);
            for minute in 0..=40 {
                let now = 1000.0 + 60.0 * f64::from(minute);
                let mut look = || (Some(screens(now)), None);
                let mut owed = || (Some(true), None);
                let mut answer = |_: &str, p: &crate::cliprompt::Prompt| { typed.borrow_mut().push((now, p.spelled.clone())); result.clone() };
                let mut live = || running.then(|| "a call is open".to_owned());
                last = pane_reading(&mut watch, "devin-seat", now, &settings, &mut look, &mut owed, Some(&mut answer), Some(&mut live));
                fired += usize::from(last.firing == Some(true));
            }
            (typed.into_inner(), last, fired)
        };
        let still = |_: f64| page.clone();
        let (typed, last, fired) = run(&still, false, Err("its input box is not back; esc was pressed 2 time(s) and no more".into()));
        assert_eq!(typed, [(1600.0, "esc".to_owned())], "once, at seats.frame_stale_s: {last:?}");
        assert!(fired == 31 && last.since == Some(1000.0) && last.reading.as_deref().is_some_and(|r| r.contains("not back")), "one episode, with why: {fired} {last:?}");
        let (typed, last, fired) = run(&still, true, Ok(String::new()));
        assert!(typed.is_empty() && fired == 0, "a running turn gets no esc: {typed:?} {last:?}");
        let (typed, last, fired) = run(&|now| format!("Running tools {now}\n{page}"), false, Ok(String::new()));
        assert!(typed.is_empty() && fired == 0, "a screen that still changes gets no esc: {typed:?} {last:?}");
        // Failed in one page and shown the next: still the same stand, no second try.
        let (typed, last, _) = run(&|now| if now <= 1600.0 { page.clone() } else { HelperPane::list() }, false, Err("not back".into()));
        assert_eq!(typed.len(), 1, "{last:?}");
        let (typed, _, fired) = run(&|now| if now <= 1600.0 { page.clone() } else { HelperPane::chat() }, false, Ok(String::new()));
        assert_eq!((typed.len(), fired), (1, 0));
    }

    // danger: lost-data: a Yes to a dangerous removal, or a key into a page that is a person's, cannot be taken back.
    #[test]
    fn a_permission_question_gets_one_esc_and_one_line_and_no_other_page_does() {
        use crate::cliprompt::tests::{CLAUDE_ACCOUNT, CLAUDE_CHOICE, CLAUDE_EXIT_DIALOG, CLAUDE_PERMISSION, CLAUDE_TRUST_357};
        let settings = PaneSettings { prompt_stall_s: 60.0, ..pane_settings() };
        let run = |screen: &dyn Fn(f64) -> String, owed_rows: bool, result: Result<String, String>| {
            let typed = std::cell::RefCell::new(Vec::new());
            let (mut watch, mut said, mut fired, mut last) = (PaneWatch::default(), Vec::new(), 0, PaneRecord::default());
            for minute in 0..=20 {
                let now = 1000.0 + 60.0 * f64::from(minute);
                let mut look = || (Some(screen(now)), None);
                let mut owed = || (Some(owed_rows), None);
                let mut answer = |_: &str, p: &crate::cliprompt::Prompt| { if *p == crate::cliprompt::dismiss_row() { typed.borrow_mut().push(now); } result.clone() };
                last = pane_reading(&mut watch, "claude-seat", now, &settings, &mut look, &mut owed, Some(&mut answer), None);
                said.extend(last.say.clone().map(|line| (now, line)));
                fired += usize::from(last.firing == Some(true));
            }
            (typed.into_inner(), said, fired, last)
        };
        let gone = |now: f64| if now <= 1120.0 { CLAUDE_PERMISSION.to_owned() } else { "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} \n".to_owned() };
        for owed_rows in [true, false] {
            let (typed, said, fired, last) = run(&gone, owed_rows, Ok(String::new()));
            assert_eq!((typed, fired), (vec![1120.0], 0), "{last:?}");
            assert!(said.len() == 1 && said[0].1.contains("rm -rf ./scratch-out") && said[0].1.contains("--stdin"), "{said:?}");
        }
        for (harness, no) in [("claude-native", true), ("claude-proxy", true), ("vendor-cli", false), ("agy", false), ("", true), ("claude", true), ("vendor-cli", true), ("claude-proxy", false)] {
            let said = crate::duty::may_answer(harness, no);
            assert_eq!(said.is_ok(), matches!(harness, "claude-native" | "claude-proxy" if no) || matches!(harness, "vendor-cli" | "agy" if !no), "{harness} {no}: {said:?}");
        }
        let still = |_: f64| CLAUDE_PERMISSION.to_owned();
        let (typed, said, fired, last) = run(&still, false, Ok(String::new()));
        assert_eq!((typed.len(), said.len()), (1, 1), "once a question: {last:?}");
        assert!(fired > 0 && last.reading.as_deref().is_some_and(|r| r.contains("still stands")), "{last:?}");
        let (_, said, fired, last) = run(&still, false, Err("it is held (a person)".into()));
        assert!(said.is_empty() && fired > 0 && last.reading.as_deref().is_some_and(|r| r.contains("not pressed")), "{last:?}");
        let three = CLAUDE_PERMISSION.replace("   2. No", "   2. Yes, and don't ask again\n   3. No");
        assert_eq!(run(&|_| three.clone(), false, Ok(String::new())).0.len(), 1);
        for (name, page) in [
            ("an agent's own choices", CLAUDE_CHOICE.replace("Which day do we move the machines?", "Do you want to proceed?")),
            ("a file edit", CLAUDE_PERMISSION.replace("Do you want to proceed?", "Do you want to make this edit to x.rs?")),
            ("a second option that is no yes", CLAUDE_PERMISSION.replace("   2. No", "   2. Delete it all\n   3. No")),
            ("answered, the box back", format!("{CLAUDE_PERMISSION}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} \n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  bypass permissions on\n")),
            ("trust", CLAUDE_TRUST_357.to_owned()),
            ("account", CLAUDE_ACCOUNT.to_owned()),
            ("exit", CLAUDE_EXIT_DIALOG.to_owned()),
            ("limit", "Add AI credits\n\u{276f} 1. Yes\n  2. No\n".to_owned()),
            ("bypass", "WARNING: Claude Code running in Bypass Permissions mode\n\u{276f} 1. No, exit\n  2. Yes, I accept\n".to_owned()),
            ("login", "Select login method:\n\u{276f} 1. Claude account\n  2. Console account\n".to_owned()),
        ] {
            let typed = run(&|_| page.clone(), false, Ok(String::new())).0;
            assert!(typed.is_empty(), "{name}: {typed:?}");
        }
    }

    #[test]
    fn memory_kb_refuses_symlinked_proc_status_wave6() {
        let dir = std::env::temp_dir().join(format!("fleetd-seats-health-w6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("1001")).unwrap();
        std::fs::create_dir_all(dir.join("1002")).unwrap();
        let real_status = dir.join("1001/status");
        std::fs::write(&real_status, "Name:\tworker\nVmRSS:\t2048 kB\nVmSwap:\t512 kB\n").unwrap();
        std::os::unix::fs::symlink(&real_status, dir.join("1002/status")).unwrap();
        assert_eq!(
            memory_kb(1001, dir.to_str().unwrap()),
            Some(2560),
            "regular proc status must parse VmRSS + VmSwap"
        );
        assert_eq!(
            memory_kb(1002, dir.to_str().unwrap()),
            None,
            "memory_kb must refuse a symlinked proc status file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: login: health.rs's older login matcher must not treat mid-line prose quoting agy sign-in sentences as a login prompt.
    #[test]
    fn is_login_requires_line_start_for_agy_signin_sentences() {
        for prose in [
            "I cured the case where agy says: You are not logged into Antigravity",
            "Handled: Authentication required. Please visit the URL to log in",
            "Note: Launch the CLI without arguments to sign in is printed on stderr",
            "When agy says please sign in to view account usage, mark red",
        ] {
            assert!(!is_login(prose), "mid-line prose must not match is_login: {prose:?}");
            assert_ne!(error_screen(prose), Some("login prompt"), "error_screen must not call prose a login prompt: {prose:?}");
        }
        for genuine in [
            "You are not logged into Antigravity.",
            "⚠ You are not logged into Antigravity.",
            "Authentication required. Please visit the URL to log in:",
            "⚠ Authentication required. Please visit the URL to log in:",
            "Launch the CLI without arguments to sign in.",
            "⚠ Launch the CLI without arguments to sign in.",
            "Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.",
            "Please sign in to view account usage.",
            "Please run /login",
            "Invalid API key",
            "Select login method",
        ] {
            assert!(is_login(genuine), "genuine login prompt must match is_login: {genuine:?}");
        }
    }
}
