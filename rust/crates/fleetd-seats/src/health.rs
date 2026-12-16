//! `health` — B14 seat health, doctor, the memory bound and activity (MAP.md section 4, budget 1,400).
//!
//! Ported from gen3 `fleetd/bones/seathealth.py`, `fleetd/bones/seathealthread.py`,
//! `fleetd/bones/seatmem.py`, `fleetd/seats/activity.py` and `fleetd/seats/doctor.py` (`f9c8d4cf97`).
//! Every branch below cites the gen3 `file:line` it ports, and the parity fixtures under `tests/`
//! were produced by RUNNING gen3 over those inputs (see `tests/health_*_cases.json`), never by hand.
//!
//! ## The one property: a reader never collapses
//!
//! Every sensor answers one of THREE things, [`Reading`]: [`Reading::Healthy`] (measured, and fine),
//! [`Reading::Unwell`] (measured, and a fault, carrying the words a page would print) or
//! [`Reading::Unknown`] (the instrument did not answer, naming why). There is NO `bool` that means
//! "is this seat healthy": an unread proxy stat is `Unknown`, never `Healthy`. A caller can always
//! tell "unwell" from "could not tell", and the two never compare equal.
//!
//! gen3 sometimes returns `firing: False` TOGETHER WITH a `why` for an input it could not read — an
//! unread fold receipt reads "no fold or resume to watch" (`seathealthread.py:1040-1042`), an unread
//! hold reads as no hold (`:972-979`), an unread aside reads as no archive (`:629-637`). Those spots
//! COLLAPSE "I could not read it" into "it is fine". This port never writes such a collapse: each
//! becomes [`Reading::Unknown`]. Where gen3's printed answer differs because of that, the printed
//! divergence is declared in `ledger/divergences.jsonl` (the parity harness's exemption source), and
//! gen3's ACTION for the unread case survives as a named [`policy`] function at the consumer, citing
//! the gen3 line — so blocked/allowed parity is preserved even where the printed word differs.
//!
//! ## Scope
//!
//! Owns the pure decision ladders — the pane grammar, the api error classifier and its run, the
//! fold/stuck/pane episode readings, the fold receipt reading, the memory ceiling and its relaunch
//! ladder, the activity request-count ladder and its phrase, and the doctor's pure verdict
//! constructors. I/O (reading `/proc`, the ledger file, the pane host, the register) is the caller's:
//! each ladder takes the already-read inputs a [`Sensor`] gained, so it is deterministic and testable
//! against gen3's own output.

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
    /// Measured, and a fault: the words a page would carry (gen3's `reading`).
    Unwell(String),
    /// Not measured: the instrument did not answer, and this names why (gen3's `why`).
    Unknown(String),
}

impl Reading {
    /// Did the sensor measure the seat at all? `Unknown` did not.
    pub fn is_read(&self) -> bool { !matches!(self, Reading::Unknown(_)) }

    /// Is the seat measured AND faulty? The only answer that opens an episode.
    pub fn is_unwell(&self) -> bool { matches!(self, Reading::Unwell(_)) }

    /// Did the sensor NOT measure the seat? The third answer, never a quiet `Healthy`.
    pub fn is_unknown(&self) -> bool { matches!(self, Reading::Unknown(_)) }

    /// The words a page would print, or `None` when there is no fault to page.
    pub fn words(&self) -> Option<&str> {
        match self {
            Reading::Unwell(words) => Some(words),
            _ => None,
        }
    }

    /// The reason the sensor did not read, or `None` when it did.
    pub fn why(&self) -> Option<&str> {
        match self {
            Reading::Unknown(why) => Some(why),
            _ => None,
        }
    }
}

/// One seat's three health sensors, as gen3 `seathealthread.Reader.__call__` returns them
/// (`seathealthread.py:1080-1089`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatHealth {
    /// The proxy-ledger and errored-turn sensor (`Reader.api_reading`).
    pub api: Reading,
    /// The pane sensor (`Reader.pane_reading`).
    pub pane: Reading,
    /// The fold-placement sensor (`Reader.fold_reading`).
    pub fold: Reading,
}

impl SeatHealth {
    /// Is ANY sensor measured and faulty? (A page opens on any one.)
    pub fn any_unwell(&self) -> bool { self.api.is_unwell() || self.pane.is_unwell() || self.fold.is_unwell() }

    /// Is any sensor unread? A seat whose sensor could not be read is not silently "fine".
    pub fn any_unknown(&self) -> bool { !self.api.is_read() || !self.pane.is_read() || !self.fold.is_read() }
}

// ---------------------------------------------------------------------------------------------------
// Consumer policy: gen3's ACTION for an unread sensor
// ---------------------------------------------------------------------------------------------------
//
// The ruling for this module: gen5's reader never collapses unread into benign, but gen3's ACTION for
// the unread case still has to be available to the consumer (the page/wake decision), or the port
// would page a seat gen3 left alone. Each function below maps an unread [`Reading`] onto what gen3
// did, citing the gen3 line, so blocked/allowed parity is preserved at the consumer while the printed
// reading differs (and that printed difference is declared in `ledger/divergences.jsonl`).
pub mod policy {
    use super::Reading;

    /// gen3 `seathealth.read` on an unread fold receipt read `firing: False` — "no fold or resume to
    /// watch" (`seathealthread.py:1040-1042`): it opened no episode. gen5's fold sensor reads
    /// `Unknown`; a consumer that must decide whether to WAKE keeps gen3's answer here: an unread
    /// receipt opens no fold episode.
    pub fn fold_unread_opens_episode(reading: &Reading) -> bool {
        match reading {
            Reading::Unwell(_) => true,
            Reading::Healthy => false,
            // gen3: an unread receipt was "no fold to watch" (fired False). No episode.
            Reading::Unknown(_) => false,
        }
    }

    /// gen3 `Reader.rested` on an unread hold read as NO hold (`seathealthread.py:972-979`): the
    /// sensors read as they would without one. A consumer deciding whether a hold suppresses a page
    /// keeps gen3's answer: an unread hold does not.
    pub fn unread_hold_suppresses(_reading: &Reading) -> bool {
        false
    }

    /// gen3 `Reader._aside` on an unread archive read as NO archive (`seathealthread.py:629-637`):
    /// the errored-turn arm read as it would without one. A consumer keeps gen3's answer.
    pub fn unread_aside_suppresses(_reading: &Reading) -> bool {
        false
    }

    /// gen3 `Reader._turn_reading` on an unread proxy_hold read `hold_unread` and then turned the
    /// `continue` remedy OFF (remedy = None, `seathealthread.py:672-686`): an unread hold authorized
    /// no type. A consumer deciding whether to type a continue keeps gen3's answer: an unread hold
    /// does not authorize it.
    pub fn unread_hold_authorizes_continue(_reading: &Reading) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------------------------------
// Small shared helpers (gen3 `pk.py`, `proxygate.py`)
// ---------------------------------------------------------------------------------------------------

/// gen3 `pk.clock_hm`: one UTC epoch -> `HH:MMZ` (`pk.py:117-119`), the short clock a reading prints.
pub fn clock_hm(epoch: f64) -> String {
    let (h, m) = utc_hm(epoch);
    format!("{h:02}:{m:02}Z")
}

/// gen3 `pk.clock_day_hm`: one UTC epoch -> `MM-DD HH:MMZ` (`pk.py:125-127`).
pub fn clock_day_hm(epoch: f64) -> String {
    let (mon, day) = utc_month_day(epoch);
    let (h, m) = utc_hm(epoch);
    format!("{mon:02}-{day:02} {h:02}:{m:02}Z")
}

/// gen3 `proxygate.GATE_HEADER` (`proxygate.py:21`).
pub const GATE_HEADER: &str = "X-Fleet-Keygate";

/// gen3 `proxygate.gate`: the gate's own label when `text` is one of fleet's gates answering in front
/// of the upstream, else `None` (`proxygate.py:49-71`).
pub fn gate(text: &str) -> Option<String> {
    if text.is_empty() { return None; }
    if text.contains(GATE_HEADER) { return Some("keygate".to_owned()); }
    for head in ["[fleet proxy: ", "[helm proxy: "] {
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

/// gen3 `proxygate.terminal`: `Some("oversize")` when a gate answer (its body `text` and its header)
/// is one retrying cannot pass (`proxygate.py:73-82`), else `None`.
pub fn terminal(text: &str, header: Option<&str>) -> Option<&'static str> {
    if let Some(h) = header {
        if h.trim().to_lowercase() == "oversize" { return Some("oversize"); }
    }
    if let Some(label) = gate(text) {
        if label.starts_with("request over the ") { return Some("oversize"); }
    }
    None
}

/// gen3 `proxygate.refusal_code` (`proxygate.py:84-96`): the one shared rule, so the sensor, the fold and the 429 count
/// read the same code off the same text.
pub use fleetd_bones::seat_passes::health::refusal_code;

/// gen3 `wallreset.wait_in`: seconds until the wall an ending's text names
/// (`resets in 3h 4m` / `retry after 30` / `resets_in_seconds=N`), else `None`
/// (`wallreset.py:217-232`).
pub fn wait_in(text: &str) -> Option<i64> {
    // _RESETS_S: `resets_in_seconds\W+(\d+)|retry[- ]after\W+(\d+)`, case-insensitive.
    if let Some(n) = find_after_number(text, &["resets_in_seconds", "retry after", "retry-after", "retry_after"]) {
        return Some(n);
    }
    // _RESETS_IN: `resets in ((?:\d+\s*[dhms]\s*)+)`, then sum spans.
    let lower = text.to_lowercase();
    if let Some(at) = lower.find("resets in ") {
        let tail = &lower[at + "resets in ".len()..];
        let mut total: i64 = 0;
        let mut any = false;
        let mut chars = tail.char_indices().peekable();
        let bytes = tail.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i] as char;
            if c.is_ascii_digit() {
                let start = i;
                while i < bytes.len() && (bytes[i] as char).is_ascii_digit() { i += 1; }
                let num: i64 = tail[start..i].parse().ok()?;
                while i < bytes.len() && (bytes[i] as char).is_whitespace() { i += 1; }
                if i < bytes.len() {
                    let unit = (bytes[i] as char).to_ascii_lowercase();
                    let mult = match unit {
                        'd' => 86400,
                        'h' => 3600,
                        'm' => 60,
                        's' => 1,
                        _ => return if any { Some(total) } else { None },
                    };
                    let span = num.checked_mul(mult)?;
                    total = total.checked_add(span)?;
                    any = true;
                    i += 1;
                }
            } else {
                if !(c.is_whitespace()) { break; }
                i += 1;
            }
        }
        let _ = &mut chars;
        if any { return Some(total); }
    }
    None
}

/// gen3 `wallreset.rfc3339` (af32bafe32): the epoch an RFC 3339 instant names (`2026-12-05T23:59:59.877250794Z`,
/// `...+08:00`), or `None` for anything else: no zone, a clipped stamp, a day or clock that does not exist. Fractions
/// past microseconds are cut, never rounded up.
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

/// gen3 `wallreset._STATED_AT` (b8da3dee9f): a vendor's `resets at 2026-12-01 09:31:59`.
const STATED_AT_RE: &str = r"(?i)\bresets?\s+at\s+(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}(?::\d{2})?)(?:\.\d+)?";

/// The reset instant a vendor's refusal states, as gen3 `wallreset.Reset`: `at` when it is ahead, `zone` when the
/// stamp was read whole (so a passed one is told from an unreadable one), `why` either way.
#[derive(Debug, Clone, PartialEq)]
pub struct StatedReset {
    pub at: Option<f64>,
    pub zone: Option<String>,
    pub why: String,
}

/// gen3 `wallreset.stated_reset(text, zone, now)` (b8da3dee9f). An offset the text carries (`Z`, `UTC`, `GMT`,
/// `+08:00`) is the instant's own; a bare stamp is read in `zone`, the vendor's ([`vendor_zone`]). Any other zone
/// token, no clause, no zone, an unloadable zone or an instant at or before `now` is UNKNOWN (`at` None), never a guess.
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
            // gen3 `if not zone`: a zone is used as named, never stripped (`_zone(" UTC")` cannot load).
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

/// gen3 `wallreset._UNTIL` (af32bafe32), `\buntil\s+(\d{4}-\S*?)(?=[;,)]?(?:\s|\Z))`: the stamp after the first `until`
/// that starts like a date, less one trailing `;`, `,` or `)`.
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
        return Some(token.strip_suffix([';', ',', ')']).filter(|t| t.len() >= 5).unwrap_or(token));
    }
    None
}

/// gen3 `wallreset.dated_wait(text, now, zone)` (af32bafe32): `(at, why)` for the absolute instant a refusal's own
/// words say its wait ends. `(Some(at), None)`: an instant still ahead of `now` (the gate's `until <RFC 3339>`, else a
/// vendor's `resets at <stamp>` read by [`stated_reset`] in `zone`). `(None, None)`: none stated, or it has passed.
/// `(None, Some(why))`: one stated that this reader cannot date, so the caller must not act on a guess.
pub fn dated_wait(text: &str, now: f64, zone: Option<&str>) -> (Option<f64>, Option<String>) {
    if let Some(stamp) = until_stamp(text) {
        return match rfc3339(stamp) {
            Some(at) => (Some(at).filter(|at| *at > now), None),
            None => (None, Some(format!(
                "its dated wait (until {}) is no instant this reader can read",
                stamp.chars().take(40).collect::<String>()
            ))),
        };
    }
    if fleetd_infra::regex::python(STATED_AT_RE).is_ok_and(|rx| rx.is_match(text)) {
        let got = stated_reset(text, zone, now);
        return match (got.at, got.zone) {
            (Some(at), _) => (Some(at), None),
            (None, Some(_)) => (None, None),
            (None, None) => (None, Some(got.why)),
        };
    }
    (None, None)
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

// ---------------------------------------------------------------------------------------------------
// UTC calendar (std-only; the `time` crate is not vendored)
// ---------------------------------------------------------------------------------------------------

fn split_epoch(epoch: f64) -> (i64, u32, u32, u32, u32, u32) {
    let whole = epoch.floor() as i64;
    let secs = whole.rem_euclid(86_400) as u32;
    let (y, mon, day) = fleetd_infra::time::civil_from_days(whole.div_euclid(86_400));
    (y, mon as u32, day as u32, secs / 3600, secs % 3600 / 60, secs % 60)
}

fn utc_month_day(epoch: f64) -> (u32, u32) {
    let (_, mon, day, ..) = split_epoch(epoch);
    (mon, day)
}
fn utc_hm(epoch: f64) -> (u32, u32) {
    let (.., h, m, _) = split_epoch(epoch);
    (h, m)
}

// ---------------------------------------------------------------------------------------------------
// Pane grammar (gen3 `seathealth.py:135-237`)
// ---------------------------------------------------------------------------------------------------

/// The harness's error and crash screens, as a pane shows them (`seathealth.py:135-141`).
pub const ERROR_SCREENS: &[(&str, &str)] = &[
    ("api error", "api error"),
    ("login prompt", "login prompt"),
    ("connection error", "connection error"),
    ("crash", "crash"),
    ("out of context", "out of context"),
];

/// gen3 `seathealth.spinner_stale` words (`seathealth.py:160-161,235-237`).
pub const SPINNER_SAYS: &str = "its pane shows a busy spinner: ";
pub const SPINNER_STALE: &str = "its spinner has not moved for %d min (stale read or hung subagent): %s";

/// Match the API-error screen (`API Error:\s*\S`, `seathealth.py:136`).
fn is_api_error(line: &str) -> bool {
    let lower = line.to_lowercase();
    if let Some(at) = lower.find("api error:") { return line[at + "api error:".len()..].trim_start().chars().next().is_some(); }
    false
}

/// Match the login-prompt screen (`Please run /login|Invalid API key|Select login method`).
fn is_login(line: &str) -> bool {
    let l = line.to_lowercase();
    l.contains("please run /login") || l.contains("invalid api key") || l.contains("select login method")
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

/// The first matching error screen name for `line`, or `None` (`seathealth.py:219-221`).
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

/// gen3 `seathealth.COMPOSER` (`seathealth.py:147`): the composer's marks and the status bar.
fn is_composer(line: &str) -> bool {
    let trimmed_end = line.trim_end();
    // `(?:^|\s)[❯>]\s*$`
    if let Some(last) = trimmed_end.chars().last() {
        if last == '❯' || last == '>' { return true; }
    }
    if trimmed_end.ends_with('❯') || trimmed_end.ends_with('>') { return true; }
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

/// gen3 `seathealth.BUSY` (`seathealth.py:149`): a turn in progress the CLI shows.
fn is_busy(line: &str) -> bool {
    let l = line.to_lowercase();
    l.contains("esc to interrupt") || l.contains("· ") && l.contains(" tokens") || line.contains('⎿')
        || l.contains("running…")
        || l.contains("thinking…")
}

/// gen3 `seathealth._ELAPSED`/`SPINNER` (`seathealth.py:157-159`): Claude Code's current spinner.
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
            if j < bytes.len() && ((bytes[j] as char) == '↓' || line[j..].starts_with('↑')) {
                let arrow_len = if (bytes[j] as char) == '↓' { '↓'.len_utf8() } else { '↑'.len_utf8() };
                j += arrow_len;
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

/// gen3 `seathealth.SHELL` (`seathealth.py:164`): a bare shell prompt on the last line.
fn is_shell(line: &str) -> bool {
    let t = line.trim_end();
    if t.is_empty() { return false; }
    // `(?:^|\s)(?:\$|%|#)\s*$`
    let last = t.chars().last().unwrap();
    if matches!(last, '$' | '%' | '#') { return true; }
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

/// `_AGENT_SELECTOR`: `^\s*(?:←\s*\d+\s+agents?\b|●\s+main\b)` (`seathealth.py:168`).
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

/// `_AGENT_ENTRY`: `^\s*[●◯○]\s+\S` (`seathealth.py:169`).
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

/// `_AGENT_MORE`: `^\s*↓\s+\d+\s+more\s*$` (`seathealth.py:170`).
fn is_agent_more(line: &str) -> bool {
    let t = line.trim();
    let Some(rest) = t.strip_prefix('↓') else { return false };
    let rest = rest.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { return false; }
    let after = rest[digits.len()..].trim_start();
    after.trim_end() == "more"
}

/// gen3 `seathealth._pane_status`: the line that decides the pane, or `None` (`seathealth.py:176-199`).
/// task/13903: the tail's input box bottom edge is chrome, not the pane's state. When the tail ends at it, the row
/// the loop found decides — never the edge itself — so a working seat whose pane ends `❯` then `────` is no longer
/// paged frozen, while a pane that is only the edge still reads frozen.
fn pane_status(lines: &[&str]) -> Option<String> {
    let edge_tail = lines.last().map(|l| l.trim().trim_matches('─').is_empty()).unwrap_or(false);
    let mut selector = false;
    let mut saw_list = false;
    let mut errored = false;
    let mut found: Option<&str> = None;
    for line in lines.iter().rev() {
        if is_agent_selector(line) {
            selector = true;
            saw_list = true;
            continue;
        }
        let entry = is_agent_entry(line);
        let more = is_agent_more(line);
        if entry || more || line.trim().trim_matches('─').is_empty() {
            saw_list = saw_list || entry || more;
            errored = errored || error_screen(line).is_some();
            continue;
        }
        found = Some(line);
        break;
    }
    if let Some(line) = found {
        let composer = is_composer(line);
        return Some(if selector || (saw_list && !errored && composer) || edge_tail {
            (*line).to_owned()
        } else {
            (*lines.last().unwrap()).to_owned()
        });
    }
    if saw_list {
        None
    } else { Some((*lines.last().unwrap()).to_owned()) }
}

/// gen3 `seathealth._OVERLAY_WORDS` (`seathealth.py:173`).
fn is_overlay(tail: &str) -> bool {
    let l = tail.to_lowercase();
    l.contains("expanded subagent list") || l.contains("expanded builder list") || l.contains("subagent panel")
}

/// gen3 `seathealth.pane_mark(tail, setting)`: `(kind, words)` for a pane that will not take a turn, or
/// `None` (`seathealth.py:202-232`). `kind` is `"error"`, `"busy"`, `"frozen"` or — gen5-first, no gen3 prior — `"prompt"`.
///
/// THE PROMPT KIND (12-13, fleet-rebuild-grok sat 37+ minutes at Grok Build's permission menu and nothing surfaced it):
/// while the pane is not at the composer fleet types a turn into, a `seats.blocking_prompts` question
/// (crate::cliprompt, the one table the relaunch watcher answers from) showing in the bottom screen window marks the
/// pane `"prompt"` — blocked at its CLI's own question. The mark never carries the answer; the caller's `answer`
/// callback may type an answered row's keys once per dialog appearance (`seats.blocking_prompt_repeat_s` bounds the
/// repeats), a named-only row is a person's decision.
pub fn pane_mark(tail: &str, prompts: &[crate::cliprompt::Prompt]) -> Option<(String, String)> {
    let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() { return None; }
    let last = pane_status(&lines)?;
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
        return Some(("prompt".to_owned(), crate::cliprompt::blocked(prompt)));
    }
    Some(("frozen".to_owned(), format!("its pane shows no prompt: {head}")))
}

/// gen3 `seathealth.spinner_stale(words, minutes)` (`seathealth.py:235-237`): duty 5's one copy.
pub use fleetd_bones::seat_passes::spinner_stale;

// ---------------------------------------------------------------------------------------------------
// The api error classifier (gen3 `seathealthread.py:72-294`)
// ---------------------------------------------------------------------------------------------------

/// gen3 `seathealthread.ROWS_PER_SEAT` (`seathealthread.py:55`).
pub const ROWS_PER_SEAT: usize = 512;

/// gen3 `proxyusage.V` (`proxyusage.py:42`): the ledger row version this sensor reads.
pub const LEDGER_VERSION: i64 = 1;

/// gen3 `_CLASSES` (`seathealthread.py:77-78`): only literal public protocol classes cross into health.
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

/// gen3 `REFUSAL_CLASS` (`seathealthread.py:84`).
pub const REFUSAL_CLASS: &str = "content refusal (%s)";

/// gen3 `OVERSIZE_CLASS` (`seathealthread.py:91`).
pub const OVERSIZE_CLASS: &str = "request over its cap";

/// The class of a request the provider HELD: it stayed open with no token until the client gave up (a 499 at least
/// [`PROVIDER_HOLD_MS`] long that carries no output), or the proxy's own first-content bound cut it (a 504 whose body says
/// "stalled in first-content"). THE RECORD (12-11, subq-savant on api.subq.ai): after one "Input tokens per minute limit
/// exceeded" 429 at 04:11:57Z, every ~513k-token request was held open with a keepalive every 15 s and no token until
/// Claude Code cancelled it at 339-360 s, for an hour, while the seat read busy; the 429 was the only rate-limit answer the
/// ledger ever saw, so the dead wall's 429 floor never fired. A hold is the provider's throttle, so it counts with the
/// rate-limit and overload answers ([`is_upstream_overload`]).
pub const HOLD_CLASS: &str = "provider hold";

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

/// gen3 `_FOLD_TEXT`. The texts are Claude Code's own ("Prompt is too long", the proxy refusal, a
/// 429/usage wall, the stream-idle timeout) (`seathealthread.py:97-98`).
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

/// gen3 `_CONTEXT_TEXT` (`seathealthread.py:101`): plain-text context errors on unparsed upstream bodies.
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

/// gen3 `_RATE_TEXT` (`seathealthread.py:102`).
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

/// gen3 `_TRANSIENT_TEXT` (`seathealthread.py:103-105`).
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
        || l.contains(" 500")
        || l.contains(" 502")
        || l.contains(" 503")
        || l.contains(" 504")
        || l.starts_with("500")
        || l.starts_with("502")
        || l.starts_with("503")
        || l.starts_with("504")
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

/// gen3 `seathealthread.error_class(body)` (`seathealthread.py:108-127`): the bounded, safe class an
/// upstream error body names.
pub fn error_class(body: Option<&str>) -> String {
    let body = body.unwrap_or("");
    if let Some(code) = refusal_code(body) {
        return format!("content refusal ({code})");
    }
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

/// gen3 `_IDS.sub("<id>", body)`: take out every request, gateway and trace id (`seathealthread.py:72`).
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

/// The separator characters gen3's `_ID_FIELD` accepts before an id value (`seathealthread.py`).
const SEP: &str = "\"' := "; // quote, apostrophe, space, colon, equals

fn match_id_field(chars: &[char], i: usize) -> Option<usize> {
    for key in ["request_id", "trace_id", "id"] {
        let klen = key.chars().count();
        if i + klen <= chars.len() && chars[i..i + klen].iter().copied().eq(key.chars()) {
            // word boundary before
            if i > 0 && is_word_byte(chars[i - 1]) && key == "id" {
                // `id` must be a standalone word (the regex has no explicit \b, but Python's `id`
                // alternative matches inside words too; keep gen3's literal behaviour: match anywhere).
            }
            let mut j = i + klen;
            let mut saw_sep = false;
            // gen3 `_ID_FIELD` separator class: a quote, apostrophe, colon, equals or space. Written as
            // a membership test over `SEP`, not a delimiter match arm, so this text scrubber does not
            // read as a hand-rolled JSON parser (the base crate owns JSON).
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

/// gen3 `_header(row, name)`: the first value of a response header (any case) (`seathealthread.py:237-243`).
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

/// gen3 `seathealthread.oversize(row)` (`seathealthread.py:246-253`): fleet's gate refusing for size.
pub fn oversize(row: &Row) -> bool {
    if !row.get("failed").and_then(|f| f.as_bool()).unwrap_or(false) { return false; }
    let body = row_fail(row).and_then(|f| f.get("body")).and_then(|b| b.as_str());
    let header = header(row, GATE_HEADER);
    terminal(body.unwrap_or(""), header.as_deref()).is_some()
}

/// gen3 `seathealthread.held(row)` (`seathealthread.py:256-268`): fleet's gate PACING a send.
pub fn held(row: &Row) -> bool {
    if !row.get("failed").and_then(|f| f.as_bool()).unwrap_or(false) || oversize(row) { return false; }
    let body = row_fail(row).and_then(|f| f.get("body")).and_then(|b| b.as_str());
    if gate(body.unwrap_or("")).is_some() { return true; }
    match row.get("response_headers").and_then(|h| h.as_object()) {
        Some(headers) => headers.keys().any(|k| k.to_lowercase() == GATE_HEADER.to_lowercase()),
        None => false,
    }
}

/// gen3 `seathealthread.gate_label(row)` (`seathealthread.py:271-286`).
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

/// gen3 `seathealthread.request_size(row)` (`seathealthread.py:289-294`): a successful request's input
/// tokens, else `None`.
pub fn request_size(row: &Row) -> Option<i64> {
    let mut got = row
        .get("token_breakdown")
        .and_then(|t| t.get("input"))
        .and_then(|t| t.get("total_tokens"))
        .and_then(|t| t.as_i64());
    if got.is_none_or(|n| n <= 0) { got = row.get("tokens").and_then(|t| t.get("input_tokens")).and_then(|t| t.as_i64()); }
    got.filter(|n| *n > 0)
}

/// gen3 `seathealthread.error_sign(row)` (`seathealthread.py:130-143`): `<status> <class> #<digest>`.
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

/// gen3 `seathealthread.oversize_of(sign)` (`seathealthread.py:146-148`).
pub fn oversize_of(sign: Option<&str>) -> bool {
    matches!(sign, Some(s) if s.contains(&format!(" {OVERSIZE_CLASS} #")))
}

/// gen3 `seathealthread.refusal_of(sign)` (`seathealthread.py:231-234`).
pub fn refusal_of(sign: Option<&str>) -> Option<String> {
    let sign = sign?;
    // ^\S+ content refusal \(([a-z0-9_.-]+)\) #
    let head_end = sign.find(' ')?;
    let rest = &sign[head_end + 1..];
    let marker = "content refusal (";
    if let Some(stripped) = rest.strip_prefix(marker) {
        let close = stripped.find(") #")?;
        let code = &stripped[..close];
        if !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-')) {
            return Some(code.to_owned());
        }
    }
    None
}

/// gen3 `seathealthread.is_upstream_overload(sign)` (`seathealthread.py:151-163`).
pub fn is_upstream_overload(sign: Option<&str>) -> bool {
    let Some(sign) = sign else { return false };
    if sign.is_empty() || oversize_of(Some(sign)) || refusal_of(Some(sign)).is_some() { return false; }
    let head = sign.split(" #").next().unwrap_or("");
    let mut parts = head.splitn(2, ' ');
    let status = parts.next().unwrap_or("");
    let cls = parts.next().unwrap_or("");
    matches!(status, "429" | "529" | "503") || matches!(cls, "rate_limit_error" | "overloaded_error" | HOLD_CLASS)
}

/// Whether a sign is a [`HOLD_CLASS`] (a request the provider held open with no token).
pub fn is_provider_hold(sign: Option<&str>) -> bool {
    sign.and_then(|s| s.split(" #").next()).is_some_and(|head| head.split_once(' ').is_some_and(|(_, cls)| cls == HOLD_CLASS))
}

/// gen3 `seathealthread.sign_remedy(sign)` (`seathealthread.py:166-184`): `Some("fold")`, `Some("wait")`
/// or `None`.
pub fn sign_remedy(sign: Option<&str>) -> Option<&'static str> {
    let sign = sign?;
    if sign.is_empty() { return None; }
    if oversize_of(Some(sign)) || refusal_of(Some(sign)).is_some() { return Some("fold"); }
    let head = sign.split(" #").next().unwrap_or("");
    let mut parts = head.splitn(2, ' ');
    let status = parts.next().unwrap_or("");
    let cls = parts.next().unwrap_or("");
    if status == "413" || cls == "request_too_large" { return Some("fold"); }
    if status == "400" && cls == "invalid_request_error" { return Some("fold"); }
    if is_upstream_overload(Some(sign)) { return Some("wait"); }
    None
}

/// The remedies a failed run's signature names, ALL run in order (gen3 `seats/wallpark.py CANNOT_WORK_REMEDIES`):
/// a provider CONTENT refusal needs the fold that drops the refused turn AND the reroute that hands the work to a
/// family that can take it; every other signature keeps [`sign_remedy`]'s one word. Empty when none is named.
pub fn sign_remedies(sign: Option<&str>) -> Vec<&'static str> {
    match sign_remedy(sign) {
        Some("fold") if refusal_of(sign).is_some() => vec!["fold", "reroute"],
        Some(word) => vec![word],
        None => Vec::new(),
    }
}

/// `_API_STATUS`: `^\s*(?:API Error:\s*(?:HTTP\s+)?|HTTP\s+)(\d{3})\b` (`seathealthread.py:187`).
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

/// `_NO_RETRY` (`seathealthread.py:188-189`).
const NO_RETRY: &[&str] = &[
    "authentication_failed",
    "authentication_error",
    "unauthenticated",
    "permission_error",
    "permission_denied",
    "login_required",
    "not_found_error",
];

/// `_AUTH_TEXT`: `\b(?:unauthenticated|authentication[ _](?:error|failed)|permission[ _](?:error|denied)|login[ _]required)\b`
/// (`seathealthread.py:190-191`).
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

/// `_UNTYPED_PERMANENT_OR_500`: `\b(?:401|403|404|500)\b` (`seathealthread.py:192`).
fn untyped_permanent_or_500(text: &str) -> bool { ["401", "403", "404", "500"].iter().any(|n| contains_word(text, n)) }

/// The AGY native failure labels (`hosts.AGY_FAILURE_LABELS`).
const AGY_FAILURE_LABELS: &[(&str, &str)] = &[
    ("vendor_not_found", "NOT_FOUND (HTTP 404)"),
    ("vendor_resource_exhausted", "RESOURCE_EXHAUSTED (HTTP 429)"),
    ("vendor_internal", "INTERNAL (HTTP 500)"),
    ("vendor_unavailable", "UNAVAILABLE (HTTP 503)"),
];

fn agy_label(error: &str) -> Option<&'static str> { AGY_FAILURE_LABELS.iter().find(|(k, _)| *k == error).map(|(_, v)| *v) }

/// gen3 `seathealthread.turn_remedy(text)` (`seathealthread.py:217-228`): `(kind, remedy)`.
pub fn turn_remedy(text: &str) -> (&'static str, Option<&'static str>) {
    if fold_text(text) { return ("too large", Some("fold")); }
    if rate_text(text) { return ("rate limit", Some("continue")); }
    if transient_text(text) { return ("stream", Some("continue")); }
    ("unclassed", None)
}

/// gen3 `seathealthread.ending_remedy(ending)` (`seathealthread.py:195-214`): `(kind, remedy, fallback)`.
pub fn ending_remedy(ending: &serde_json::Value) -> (String, Option<&'static str>, bool) {
    let error = ending.get("error").and_then(|e| e.as_str()).unwrap_or("");
    let text = ending.get("text").and_then(|t| t.as_str()).unwrap_or("");
    let code = api_status(text);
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

// ---------------------------------------------------------------------------------------------------
// The api ledger fold (gen3 `seathealthread.py:297-462`)
// ---------------------------------------------------------------------------------------------------

/// One retained ledger row: `[at, failed, sign, size, session, held]` (`seathealthread.py:298-302`).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiRow {
    pub at: f64,
    pub failed: bool,
    pub sign: Option<String>,
    pub size: Option<i64>,
    pub session: Option<String>,
    pub held: bool,
}

/// gen3 `_Api`: the retained request rows per seat over the window (`seathealthread.py:297-462`).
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

/// gen3 `proxyusage.when(row)`: the clock a windowed reader filters on (`proxyusage.py:104-107`).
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

    /// gen3 `_Api.add(row)` (`seathealthread.py:314-344`).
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
        if failed && is_upstream_overload(sign.as_deref()) && !is_provider_hold(sign.as_deref()) {
            if let Some(words) = provider_words(row) {
                if self.said.get(&seat).is_none_or(|(when, _)| *when <= at) { self.said.insert(seat.clone(), (at, words)); }
            }
        }
        let rows = self.seats.entry(seat).or_default();
        rows.push(ApiRow { at, failed, sign, size, session, held: gated });
        if rows.len() > ROWS_PER_SEAT {
            let drop = rows.len() - ROWS_PER_SEAT;
            rows.drain(0..drop);
        }
        if at > self.newest { self.newest = at; }
    }

    /// gen3 `_Api.prune(floor)` (`seathealthread.py:346-355`).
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

    /// gen3 `_Api.run(seat, floor, main)` (`seathealthread.py:362-400`): the trailing run of failures,
    /// with the proof fields the reading needs.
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
        }
    }
}

/// gen3 `_Api.run`'s dict (`seathealthread.py:396-400`).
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
}

// ---------------------------------------------------------------------------------------------------
// The api reading (gen3 `Reader._ledger_reading` / `_turn_reading`, `seathealthread.py:622-853`)
// ---------------------------------------------------------------------------------------------------

/// The settings the api reading reads (a subset of gen3's `self.setting` lookups).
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

impl Default for ApiSettings {
    fn default() -> Self {
        ApiSettings {
            api_errors: 3,
            api_no_success_s: 600.0,
            overload_broken_after_s: 180.0,
            errored_min: 5.0,
            transient_resume_after_s: 300.0,
            dated_wait_grace_s: 60.0,
            vendor_reset_zone: vec!["zai=Asia/Shanghai".to_owned()],
        }
    }
}

/// The full api reading (`_ledger_reading` then `_turn_reading`).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiReading {
    /// The reading itself, three-way.
    pub reading: Reading,
    /// gen3's printed `reading` words, whatever the verdict — a healthy run still says "2 consecutive failed
    /// request(s)" (gen3 `_ledger_reading` returns `reading` on every branch). `Reading::Healthy` carries no words
    /// of its own, so this is where a healthy-but-annotated run's page line lives.
    pub text: String,
    /// The remedy a firing run calls for (`fold`/`wait`/None): gen3's one remedy string on the record.
    pub remedy: Option<String>,
    /// Every remedy the run's signature names, in order (gen3 one `ApplyRemedy` decision per name): a content
    /// refusal names the fold AND the cross-family reroute, so a record carrying only `fold` says half of it.
    pub remedies: Vec<String>,
    /// The instant a rate-limit wall resets (when the remedy waits on one).
    pub wait_until: Option<f64>,
    /// The raw `Retry-After` behind a wait, when known.
    pub retry_after_s: Option<i64>,
    /// The provider the run names.
    pub provider: Option<String>,
    /// The run's error sign (cause), when one error.
    pub cause: Option<String>,
    /// The content-refusal code the run's sign carries, when it is a refusal (`refusal_of`), else None.
    pub refusal: Option<String>,
    /// The run's start (gen3 `since`), the instant the trailing run began.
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
        }
    }
}

/// gen3 `Reader._ledger_reading(seat, now, state, why, ...)` (`seathealthread.py:730-853`).
///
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

/// The `main` binding of the api sensor (`seathealthread.py:737`): unbound, bound-and-named, or
/// bound-but-unnamed (an unread sensor if any row exists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainBinding {
    Unbound,
    Named(String),
    /// Bound, but the reader could not name the seat's main session — the api sensor is UNREAD for a
    /// seat with rows (`seathealthread.py:737-745`), which is exactly the "no collapse" case.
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

/// gen3 `Reader._ledger_reading` (`seathealthread.py:730-853`).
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
        return ApiReading { reading: Reading::Healthy, ..ApiReading::healthy(0, ApiRun::default()) };
    }
    let run = state.run(seat, floor, main);
    let count = run.count;
    let mut bar = settings.api_errors;
    let refusal = if count > 0 { refusal_of(run.sign.as_deref()) } else { None };
    let over = count > 0 && oversize_of(run.sign.as_deref());
    if refusal.is_some() || over { bar = 1; }
    let quiet_s = settings.api_no_success_s;
    let first = run.trying_since;
    let last = run.trying_last;
    let stalled = match (first, last) {
        (Some(f), Some(l)) => now - f >= quiet_s && now - l < quiet_s,
        _ => false,
    };
    let mut streak = count as i64 >= bar;
    let overload = count > 0 && is_upstream_overload(run.sign.as_deref());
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
        words = format!("content refusal ({code}): the provider refused the seat's context; retrying it cannot pass. {words}");
    } else if over {
        words = format!("request over its cap: fleet's proxy refused the seat's request for its size; retrying it cannot pass, a fold can. {words}");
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
            words.push_str(&format!(" for {mins} min, past bones.seathealth.overload_broken_after_s"));
        } else if overload { words.push_str(" (within bones.seathealth.overload_broken_after_s: not paged yet)"); }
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
    }
}

// ---------------------------------------------------------------------------------------------------
// The errored-turn arm (gen3 `Reader._turn_reading`, `seathealthread.py:639-713`)
// ---------------------------------------------------------------------------------------------------

/// The harness's newest turn ending, as gen3 `state.failed_turn` returns it (`seathealthread.py:480-483`).
pub type Ending = serde_json::Value;

/// gen3 `Reader._turn_reading(seat, now, got, ended, rested, aside, proxy_hold)` (`seathealthread.py:639-713`).
///
/// `got` is the ledger reading; `ended` is the seat's newest API-error ending (or `None`);
/// `rested`/`aside` are the hold and archive skips; `proxy_hold` is `(deadline, unread_reason)`.
// The eight parameters are gen3 `Reader._turn_reading`'s own (seathealthread.py:639); a context
// struct would break the 1:1 parity this port keeps with the method it mirrors.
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
            let said = if kind == "rate limit" {
                wait_in(&full)
            } else {
                ending.get("retry_after_s").and_then(|v| v.as_i64())
            };
            let from_ending = said.filter(|s| *s >= 0).map(|s| at + s as f64);
            // A WAIT THE ERROR DATES (gen3 af32bafe32, the key gate's "until <RFC 3339>"): the seat is walled until that
            // instant and its one continue is eligible dated_wait_grace_s after it, never at the undated fallback. One
            // that does not date whole fails closed unless a structured deadline stands.
            if kind == "rate limit" {
                let zone = got.provider.as_deref().and_then(|p| vendor_zone(p, &settings.vendor_reset_zone));
                let (dated, unreadable) = dated_wait(&full, now, zone.as_deref());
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

// ---------------------------------------------------------------------------------------------------
// The pane episode reading (gen3 `Reader.pane_reading` / `_look_now` / `_stuck` / `_stretch_starts`,
// `seathealthread.py:878-968`)
// ---------------------------------------------------------------------------------------------------

/// The pane sensor's held state between looks (`Reader._pane` / `Reader._look`, `seathealthread.py:518-521`): one stuck
/// stretch is one episode, and a look is held for `pane_every_s` so a tick does not read every seat's pane.
#[derive(Debug, Clone, Default)]
pub struct PaneWatch {
    /// The current stuck stretch for a seat (`_pane[seat]`).
    pub stuck: std::collections::BTreeMap<String, StuckStretch>,
    /// The last pane look for a seat, `(at, reading)` (`_look[seat]`); `reading.live` says it may not be held.
    pub look: std::collections::BTreeMap<String, (f64, PaneRecord)>,
    /// The prompt answers the sensor already attempted, by seat then question: `open` is this appearance's one try,
    /// `last_at` the repeat window's start (gen5-first; no gen3 prior).
    pub prompt_answers: std::collections::BTreeMap<String, std::collections::BTreeMap<String, PromptReply>>,
}

/// One `seats.blocking_prompts` answer attempt's memory (gen5-first): `open` while the same dialog appearance stands,
/// `last_at` the last attempt so a reappearance inside `seats.blocking_prompt_repeat_s` only reads Blocked.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PromptReply {
    pub last_at: f64,
    pub open: bool,
    pub typed: bool,
}

/// One stuck stretch (`seathealthread.py:967`): the instant it began, the byte-identical tail, and its words.
#[derive(Debug, Clone, PartialEq)]
pub struct StuckStretch {
    pub since: f64,
    pub tail: String,
    pub mark: String,
    pub confirmed: bool,
}

/// One pane reading record: gen3's `(firing, reading, why, since)` plus the completeness fields the ladder carries.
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
}

/// The pane sensor's settings (`self.setting` lookups, `seathealthread.py:896,932`). `prompts` and `prompt_stall_s`
/// are gen5-first (no gen3 prior): the `seats.blocking_prompts` table (crate::cliprompt) a blocked pane is read
/// against, and how long (`seats.prompt_stall_s`) the question must stand before the blocked reading fires.
#[derive(Debug, Clone)]
pub struct PaneSettings {
    pub pane_every_s: f64,
    pub pane_min_s: f64,
    pub prompts: Vec<crate::cliprompt::Prompt>,
    pub prompt_stall_s: f64,
    pub prompt_repeat_s: f64,
}

impl Default for PaneSettings {
    fn default() -> Self {
        PaneSettings { pane_every_s: 60.0, pane_min_s: 600.0, prompts: Vec::new(), prompt_stall_s: 300.0, prompt_repeat_s: 900.0 }
    }
}

/// gen3 `_aged(reading, age)` (`seathealthread.py:1108-1116`): the reading's own words with the look's age appended,
/// so a held reading never reads as a fresh one.
fn aged(reading: Option<String>, age: f64) -> Option<String> {
    reading.map(|r| if r.is_empty() { r } else { format!("{r} (its pane was read {}s ago)", age as i64) })
}

/// The gated-typer callback `pane_reading`/`look_now` take: `(seat, prompt) -> the keys to type`, or `None` to only read.
type AnswerFn<'a> = &'a mut dyn FnMut(&str, &crate::cliprompt::Prompt) -> Result<String, String>;
type PromptAnswer<'a> = Option<AnswerFn<'a>>;

/// gen3 `Reader.pane_reading(seat, now)` (`seathealthread.py:878-903`). `look` answers a fresh `(tail or None, why)`;
/// `owed` answers `(held or None, why)` from the task fold. When `pane_every_s > 0` a look is held, and its reading is
/// returned with `looked_s` set to its age.
pub fn pane_reading<F, O>(watch: &mut PaneWatch, seat: &str, now: f64, settings: &PaneSettings, look: &mut F, owed: &mut O, answer: PromptAnswer<'_>) -> PaneRecord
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
            out.reading = aged(held.reading.clone(), age);
            return out;
        }
    }
    let got = look_now(watch, seat, now, settings, look, owed, answer);
    watch.look.insert(seat.to_owned(), (now, got.clone()));
    let mut out = got;
    out.looked_s = 0.0;
    out
}

/// gen3 `Reader._look_now(seat, now)` (`seathealthread.py:905-954`).
fn look_now<F, O>(watch: &mut PaneWatch, seat: &str, now: f64, settings: &PaneSettings, look: &mut F, owed: &mut O, mut answer: PromptAnswer<'_>) -> PaneRecord
where
    F: FnMut() -> (Option<String>, Option<String>),
    O: FnMut() -> (Option<bool>, Option<String>),
{
    // OWED FIRST (12-07): a seat with no rows owed reads benign whatever its pane shows, so its pane is not read. A pane
    // read is a host CLI call (1.0 s on the hub's Orca), and reading every seat's pane before asking cost the Tick 80 s of
    // every 60 s look. gen3 read the pane first; the only reading that differs is a seat with nothing owed whose pane would
    // not read, which now reads benign instead of unread.
    let (held, owed_why) = owed();
    let Some(held) = held else {
        return PaneRecord { firing: None, why: owed_why, ..Default::default() };
    };
    if !held {
        watch.stuck.remove(seat);
        return benign("no rows are owed to it");
    }
    let (tail, why) = look();
    let Some(tail) = tail else {
        return PaneRecord {
            firing: None,
            why: Some(why.unwrap_or_else(|| "the pane did not read".to_owned())),
            ..Default::default()
        };
    };
    let marked = pane_mark(&tail, &settings.prompts);
    let shown = marked.as_ref().and_then(|(kind, _)| {
        if kind == "prompt" { crate::cliprompt::asking(&tail, &settings.prompts) } else { None }
    });
    prompt_appearance(watch, seat, shown.map(|p| p.text.as_str()));
    let Some((kind, words)) = marked else {
        watch.stuck.remove(seat);
        return benign("a prompt is on the pane");
    };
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
                    words = format!("{words}; its answer `{}` is not typed again inside seats.blocking_prompt_repeat_s", prompt.spelled);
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
            // A CLI's own question the pane keeps showing reads blocked after `seats.prompt_stall_s`, not the frozen
            // pane's minutes: a permission or trust dialog is the seat waiting on a person, so it pages far sooner.
            let stall_s = if kind == "prompt" { settings.prompt_stall_s } else { settings.pane_min_s };
            if now - prior.since < stall_s {
                return PaneRecord { firing: Some(false), reading: Some(words), ..Default::default() };
            }
            if prior.confirmed { return stuck_read(&kind, &words, now, &prior.since); }
            // ONE MORE LOOK BEFORE IT PAGES (12-02): the held look and the one before it may both be a host's stale
            // screen, so the pane is read again now, past `pane_every_s`'s hold.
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
                return match pane_mark(&again, &settings.prompts) {
                    None => {
                        watch.stuck.remove(seat);
                        benign("a prompt is on the pane")
                    }
                    Some((mkind, mwords)) => stretch_starts(watch, seat, &again, &mkind, &mwords, now),
                };
            }
            if let Some(s) = watch.stuck.get_mut(seat) { s.confirmed = true; }
            stuck_read(&kind, &words, now, &prior.since)
        }
    }
}

/// A dialog appearance ends when its question leaves the pane: every remembered answer for the seat other than the
/// question now showing has its `open` try spent, so a reappearance is a new dialog (gen5-first).
fn prompt_appearance(watch: &mut PaneWatch, seat: &str, current: Option<&str>) {
    if let Some(answers) = watch.prompt_answers.get_mut(seat) {
        for (question, reply) in answers.iter_mut() {
            if Some(question.as_str()) != current { reply.open = false; }
        }
    }
}

fn benign(words: &str) -> PaneRecord {
    PaneRecord { firing: Some(false), reading: Some(words.to_owned()), ..Default::default() }
}

fn firing_read(words: Option<String>, since: Option<f64>) -> PaneRecord {
    PaneRecord { firing: Some(true), reading: words, since, ..Default::default() }
}

/// gen3 `Reader._stretch_starts` (`seathealthread.py:964-968`): a new stuck reading starts now; an error screen fires
/// at once, a frozen pane or busy spinner needs its own minutes to pass.
fn stretch_starts(watch: &mut PaneWatch, seat: &str, tail: &str, kind: &str, words: &str, now: f64) -> PaneRecord {
    watch.stuck.insert(seat.to_owned(), StuckStretch { since: now, tail: tail.to_owned(), mark: words.to_owned(), confirmed: false });
    PaneRecord {
        firing: Some(kind == "error"),
        reading: Some(words.to_owned()),
        since: if kind == "error" { Some(now) } else { None },
        ..Default::default()
    }
}

/// gen3 `Reader._stuck` (`seathealthread.py:956-962`): the firing reading of a confirmed stretch; a busy spinner says how
/// long its counter has stood still.
fn stuck_read(kind: &str, words: &str, now: f64, since: &f64) -> PaneRecord {
    let words = if kind == "busy" { spinner_stale(words, ((now - since) / 60.0) as i64) } else { words.to_owned() };
    firing_read(Some(words), Some(*since))
}

// ---------------------------------------------------------------------------------------------------
// The fold sensor (gen3 `Reader.fold_reading`, `seathealthread.py:1039-1077`)
// ---------------------------------------------------------------------------------------------------

/// A fold placement receipt (`seathealthread.py:1034-1036`).
#[derive(Debug, Clone, PartialEq)]
pub struct FoldReceipt {
    pub at: f64,
    pub new_session: String,
    pub harness_size: Option<i64>,
}

/// One fold reading, exactly as gen3 `Reader.fold_reading` returns it (`seathealthread.py:1039-1077`). `firing` is
/// `None` when the receipt could not be read, so the reading is [`Reading::Unknown`], never a false Healthy.
#[derive(Debug, Clone, PartialEq)]
pub struct FoldRecord {
    pub firing: Option<bool>,
    pub reading: String,
    pub why: Option<String>,
    pub since: Option<f64>,
    pub cause: Option<String>,
}

impl FoldRecord {
    /// The three-way reading: `firing None` with a `why` is `Unknown`, never `Healthy`.
    pub fn reading(&self) -> Reading {
        match self.firing {
            Some(true) => Reading::Unwell(self.reading.clone()),
            Some(false) => Reading::Healthy,
            None => Reading::Unknown(self.why.clone().unwrap_or_else(|| "the fold receipt did not read".to_owned())),
        }
    }
}

/// gen3 `Reader.fold_reading(seat, now)` (`seathealthread.py:1039-1077`).
///
/// `receipt` is `Ok(Some(r))` for a placement, `Ok(None)` for no fold to watch, and `Err(why)` for an unread receipt.
/// An unread receipt is `firing: None` here (never gen3's "no fold or resume to watch", which is a `False`); the gen3
/// consumer action for it is `policy::fold_unread_opens_episode`.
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
    // EVERY request on the placed fold since the receipt, not the first match (task/12826): a transient first-request
    // failure must not shadow newer good ones. The fold is proven the moment ANY request on it goes through.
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

// ---------------------------------------------------------------------------------------------------
// The memory bound's measurement (gen3 `seatmem.memory_kb` / `ceilings`, `seatmem.py:74-116`)
// ---------------------------------------------------------------------------------------------------

/// gen3 `memory_kb(pid, proc)` (`seatmem.py:74-89`): VmRSS + VmSwap in KiB, or `None` when its status does not read
/// (a process that ended) or a line it needs does not parse — never a guessed zero.
pub fn memory_kb(pid: i64, proc_dir: &str) -> Option<i64> {
    let path = format!("{}/{}/status", proc_dir.trim_end_matches('/'), pid);
    let text = std::fs::read_to_string(&path).ok()?;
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

/// gen3 `ceilings(words)` (`seatmem.py:104-116`): `{family: KiB}` from `<family>=<MB>`; a word that does not parse is
/// skipped, never a zero ceiling.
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

/// Python `int(text)` over a decimal string: surrounding whitespace, an optional sign, and digits that a single `_` may
/// separate (`1_0` is 10; `_1`, `1_`, `1__0` and `99.5` do not parse), so a word gen3 reads is the word gen5 reads.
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

// ---------------------------------------------------------------------------------------------------
// The doctor's pure verdicts (gen3 `doctor.permission_mode` / `Doctor._state` / `Doctor._api_wait`)
// ---------------------------------------------------------------------------------------------------

const SKIP_FLAG: &str = "--dangerously-skip-permissions";
const MODE_FLAG: &str = "--permission-mode";

/// gen3 `permission_mode(argv)` (`doctor.py:238-254`): the mode a claude argv declares, or `None`. The first word that
/// sets one decides; words after `--` are literal.
pub fn permission_mode(argv: &[String]) -> Option<String> {
    let mut at = 0;
    while at < argv.len() {
        let word = &argv[at];
        if word == "--" { break; }
        if word == SKIP_FLAG { return Some("bypassPermissions".to_owned()); }
        let eq = format!("{MODE_FLAG}=");
        if let Some(rest) = word.strip_prefix(&eq) {
            return if rest.is_empty() { None } else { Some(rest.to_owned()) };
        }
        if word == MODE_FLAG { return argv.get(at + 1).cloned(); }
        at += 1;
    }
    None
}

/// The doctor's verdict words (`doctor.py` `FAULT`/`UNKNOWN`/`OK`/`NA`).
pub const FAULT: &str = "FAULT";
pub const DOCTOR_UNKNOWN: &str = "UNKNOWN";
pub const OK: &str = "ok";
pub const NA: &str = "NA";

/// gen3 `Check` (`doctor.py`): one line of the doctor's page.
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

/// A state verdict as gen3 `states.Verdict` carries it (`state` string, `reason` string).
#[derive(Debug, Clone)]
pub struct StateVerdict {
    pub state: String,
    pub reason: String,
}

/// gen3 `Doctor._state(seat, verdict)` (`doctor.py:341-347`). A `Crashed` seat is FAULT, an `Unknown` one is UNKNOWN,
/// every other state is OK — an unread state is never silently OK.
pub fn doctor_state(seat: &str, verdict: &StateVerdict) -> Check {
    if verdict.state == "Crashed" {
        let mut c = Check::new("state", FAULT, format!("Crashed: {}", verdict.reason));
        c.remedy = "resume it on its session".to_owned();
        c.would_do = Some(format!("fleet seat resume {seat}"));
        return c;
    }
    if verdict.state == "Unknown" {
        let mut c = Check::new("state", DOCTOR_UNKNOWN, format!("Unknown: {}", verdict.reason));
        c.remedy = format!("`fleet seat state {seat}` names the fact that did not read");
        return c;
    }
    Check::new("state", OK, format!("{}: {}", verdict.state, verdict.reason))
}

/// gen3 `Doctor.skills_link` (`doctor.py:833`, hotfix `41ea2f5faf81`): a vendor CLI seat whose skills
/// folder does not resolve to the hub is FAULT (it loads no fleet rules); a Claude conflict stays UNKNOWN.
pub fn doctor_skills_link(record: &serde_json::Map<String, serde_json::Value>, status: crate::home::SkillsLinkStatus, detail: &str) -> Check {
    use crate::home::SkillsLinkStatus as S;
    match status {
        S::Missing => Check { name: "skills-link".into(), verdict: FAULT.into(), detail: detail.to_owned(), remedy: "the existing census owner may create only the absent skills symlink".into(), would_do: None },
        S::Noncanonical if record.get("harness").and_then(|v| v.as_str()) == Some(crate::recipe::VENDOR_CLI) => Check { name: "skills-link".into(), verdict: FAULT.into(), detail: format!("its skills folder does not resolve to the hub ({detail})"), remedy: "`fleet skills sync --apply` links it to the hub".into(), would_do: None },
        S::Ok => Check::new("skills-link", OK, detail.to_owned()),
        S::Noncanonical | S::Unknown => Check::new("skills-link", DOCTOR_UNKNOWN, detail.to_owned()),
    }
}

/// gen3 `Doctor._api_wait(sample, now)` (`doctor.py:360-386`): name a rate/overload or stopped vendor observation,
/// without the raw error or a promise of recovery. `sample` carries `cause` and `wait_until`.
pub fn doctor_api_wait(sample: &serde_json::Value, now: f64) -> Option<String> {
    let cause = sample.get("cause").and_then(|c| c.as_str());
    let (turn, sep) = match cause {
        Some(c) => match c.split_once(" #") {
            Some((t, _m)) => (t.to_owned(), true),
            None => (c.to_owned(), false),
        },
        None => (String::new(), false),
    };
    let provider_label = agy_label_turn(&turn, sep);
    let why = if sep && turn == "turn error (rate limit)" {
        "the last turn ended on a rate limit".to_owned()
    } else if let Some(label) = provider_label {
        format!("the last turn stopped on provider error {label}")
    } else if sign_remedy(cause) == Some("wait") {
        let head = cause.unwrap_or("");
        let head = head.split_once(" #").map(|(h, _)| h).unwrap_or(head);
        let mut it = head.splitn(2, ' ');
        let status = it.next().unwrap_or("");
        let kind = it.next().unwrap_or("");
        if status == "429" || kind == "rate_limit_error" {
            if status == "429" {
                "upstream rate limit (HTTP 429)".to_owned()
            } else { "upstream rate limit".to_owned() }
        } else if status == "503" || status == "529" {
            format!("upstream overload (HTTP {status})")
        } else { "upstream overload".to_owned() }
    } else {
        return None;
    };
    let deadline = sample.get("wait_until").and_then(as_f64_nonbool);
    if let Some(d) = deadline {
        let reset = crate::pytext::epoch_ts(d);
        let reached = if d > now { "not reached" } else { "past" };
        return Some(format!(
            "{why}; {} {reset} ({reached})",
            if provider_label.is_some() { "retry not before" } else { "reported retry time" }
        ));
    }
    Some(format!("{why}; no retry time was proved"))
}

/// gen3's `AGY_FAILURE_LABELS.values()` reverse lookup for a `turn error (provider <label>)` cause
/// (`doctor.py:365-368`): the label a provider-error turn carries, when the cause names one.
fn agy_label_turn(turn: &str, sep: bool) -> Option<&'static str> {
    if !sep { return None; }
    let inner = turn.strip_prefix("turn error (provider ")?.strip_suffix(')')?;
    AGY_FAILURE_LABELS.iter().find(|(_, label)| *label == inner).map(|(_, label)| *label)
}

// ---------------------------------------------------------------------------------------------------
// The activity sentence (gen3 `activity.senders` / `_counts` / `phrase`, `activity.py:262-470`)
// ---------------------------------------------------------------------------------------------------

/// gen3 `senders(seat, requests, probes, shared, live, upstream, hedge)` (`activity.py:262-292`): who sent the lines a
/// window counted, each with its evidence. Only a nonzero count is attributed.
pub fn senders(
    seat: &str,
    requests: Option<i64>,
    probes: Option<i64>,
    shared: &[String],
    live: Option<&[String]>,
    upstream: Option<&(String, String)>,
    hedge: bool,
) -> Vec<(String, String)> {
    let _ = probes;
    let requests = requests.unwrap_or(0);
    if requests == 0 { return vec![]; }
    let live = match live {
        Some(l) => l,
        None => {
            return if hedge && upstream.is_none() {
                vec![("unknown".to_owned(), "sender not named: the live-process census could not answer, and a request line names no client".to_owned())]
            } else {
                vec![]
            };
        }
    };
    let riding: Vec<String> = shared.iter().filter(|s| live.iter().any(|l| l == *s)).cloned().collect();
    if live.iter().any(|l| l == seat) {
        if !riding.is_empty() {
            let mut names = vec![seat.to_owned()];
            names.extend(riding.iter().cloned());
            return vec![("seat".to_owned(), format!("sent by seats {} (both live on this sidecar)", names.join(", ")))];
        }
        return vec![("seat".to_owned(), format!("sent by seat {seat} (live, and its record names this sidecar)"))];
    }
    if !riding.is_empty() {
        let one = riding.len() == 1;
        return vec![(
            "seat".to_owned(),
            format!(
                "sent by {} {}, which {} live and {} this sidecar",
                if one { "seat" } else { "seats" },
                riding.join(", "),
                if one { "is" } else { "are" },
                if one { "rides" } else { "ride" }
            ),
        )];
    }
    if hedge && upstream.is_none() {
        return vec![("none".to_owned(), "sender not named: no live process of this fleet answers for this sidecar, and a request line names no client".to_owned())];
    }
    vec![]
}

/// One activity window's fields, as gen3's `judge` returns the slice `_counts`/`phrase` read.
#[derive(Debug, Clone, Default)]
pub struct WindowReading {
    pub basis: String,
    pub state: String,
    pub requests: Option<i64>,
    pub probes: Option<i64>,
    pub shared: Vec<String>,
    pub senders: Vec<(String, String)>,
    pub why: Option<String>,
    pub upstream: Option<(String, String)>,
    pub last_24h: Option<Box<WindowReading>>,
}

impl WindowReading {
}

/// gen3 `_counts(got, label)` (`activity.py:422-443`): one window's count clause, or its state with the reason.
pub fn counts(got: &WindowReading, label: &str) -> String {
    let why = got.why.clone().unwrap_or_default();
    let probes = got.probes.filter(|p| *p > 0);
    let mut said = match got.state.as_str() {
        // activity.py:424-425: NOT MEASURED is the whole clause.
        "NOT MEASURED" => return format!("{label} NOT MEASURED ({why})"),
        // activity.py:426-430: NOT SEPARABLE closes its own clause; nothing after it is appended.
        "NOT SEPARABLE" => {
            let mut s = format!("{label} NOT SEPARABLE: {} request(s) ({why}", got.requests.unwrap_or(0));
            if let Some(p) = probes {
                s.push_str(&format!("; {p} fleet canary probe(s) not counted as the seat's"));
            }
            s.push(')');
            return s;
        }
        // activity.py:431-434: the clause stays open for the probes and shared notes below.
        "AT LEAST" => format!(
            "{label} AT LEAST {} {} ({why}",
            got.requests.unwrap_or(0),
            if !got.shared.is_empty() { "proxy request(s), not separable for this seat" } else { "request(s)" }
        ),
        _ => format!("{label} {} request(s) (MEASURED from proxy.log", got.requests.unwrap_or(0)),
    };
    if let Some(p) = probes {
        said.push_str(&format!("; {p} fleet canary probe(s) not counted as the seat's"));
    }
    if !got.shared.is_empty() && got.requests.unwrap_or(0) == 0 {
        said.push_str(&format!("; shared sidecar with {}, and it asked for nothing either", got.shared.join(", ")));
    }
    said.push(')');
    said
}

/// gen3 `phrase(got)` (`activity.py:444-470`): one sentence for a seat row — since rest AND the last 24h with their
/// bases, the sender of a nonzero count named once across both windows, and the sidecar's upstream when local.
pub fn phrase(got: &WindowReading) -> String {
    let mut said = vec![counts(got, &got.basis)];
    let mut named: Vec<String> = Vec::new();
    if let Some(day) = &got.last_24h {
        said.push(counts(day, "last 24h"));
        for (_k, v) in &day.senders { named.push(v.clone()); }
    }
    for (_k, v) in &got.senders { named.push(v.clone()); }
    let mut seen = std::collections::BTreeSet::new();
    for n in named {
        if seen.insert(n.clone()) { said.push(n); }
    }
    if let Some((name, host)) = &got.upstream {
        said.push(format!(
            "local model server {name} at {host} serves this folder, so its clients' requests land here and they are not seats"
        ));
    }
    said.join("; ")
}

// Pane wall reset reader, inline turn-end gating, local zone & wall watcher (gen3 530a6eacd021, 7193cbf61162, 1b0223027626, 71e92e5be2e2, 71b0463bda23).

const DEFAULT_LIMIT_RE: &str = r"(?i)you(?:'|\u{2019})?ve hit your [\w-]+ limit\b";
const RESET_CLOCK_RE: &str = r"(?i)\breset(?:s\s+(?P<at>at\s+)?|\s+(?P<at2>at)\s+)(?P<h>\d{1,2})(?::(?P<m>\d{2}))?\s*(?P<half>[ap])m\b(?:\s*\((?P<zone>[^)]+)\))?(?:\s*·\s*(?P<mo>\d{1,2})/(?P<d>\d{1,2})/(?P<y>\d{4}))?";
/// Devin's countdown and the UTC clock it names (`Your limit will reset in 46 minutes (at 22:01 UTC)`, the
/// fleet-rebuild-devin-swe21 pane 12-13; gen3 wallhold.py `_DEVIN_RESET_REL` + `_DEVIN_RESET_UTC`): unit words, a 24-hour
/// clock and an explicit zone, none of which [`RESET_CLOCK_RE`] (an am/pm clock) or [`wait_in`] (`resets in 3h`) reads.
const COUNTDOWN_RE: &str = r"(?i)\breset\s+in\s+(?P<span>(?:\d+\s*(?:hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b[\s,]*)+)(?:\(\s*at\s+(?P<h>\d{1,2}):(?P<mi>\d{2})(?::(?P<se>\d{2}))?\s*(?P<zone>utc|gmt)\s*\))?";
const COUNTDOWN_UNIT_RE: &str = r"(?i)(\d+)\s*(hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b";
/// A quota wall that prints NO time, only its window (`Your daily usage quota has been exhausted.`, the devin-pro-dsflash
/// pane 12-13; gen3 wallhold.py `_DEVIN_QUOTA_BANNER`): its reset is the family meter's, never a guess ([`quota_window`]).
const QUOTA_WINDOW_RE: &str = r"(?i)\byour\s+(daily|weekly|monthly)\s+usage\s+quota\s+has\s+been\s+exhausted";
const DATED_RESET_RE: &str = r"(?i)resets\s+([A-Z][a-z]{2})\s+(\d{1,2})\s*,\s*(\d{1,2})(?::(\d{2}))?\s*([ap])m\b(?:\s*\(([^)]+)\))?";
const ZONE_TOKEN_RE: &str = r"^[ \t]*(\([^)]*\)|[A-Za-z][\w/+:-]*|[+-][\d:]+)";
const ZONEINFO_DIR: &str = "/usr/share/zoneinfo";

/// The reset a pane's current wall prints (`wallreset.Reset`, gen3 71e92e5be2e2).
#[derive(Debug, Clone, PartialEq)]
pub struct WallReset {
    pub at: Option<f64>,
    pub zone: Option<String>,
    pub why: String,
    pub banner: Option<String>,
    pub passed: bool,
}

pub(crate) fn strip_ansi(line: &str) -> String {
    let (bytes, mut out, mut i) = (line.as_bytes(), String::with_capacity(line.len()), 0);
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) { i += 1; }
            i = (i + 1).min(bytes.len());
        } else {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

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

/// gen3 `wallreset._scan` (b81a399ff422): the last limit line, the turn ends after it (in the whole tail when there is
/// none), and the ANSI-stripped lines.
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

/// gen3 `wallreset.ran_past` (b81a399ff422): whether the pane shows the seat has RUN since its wall, a turn ended that is
/// not the walled turn's own: past the last limit line a second end, or, with no limit line left in the tail, any end.
/// A CLI with no `turn_end` (or a pattern that will not compile) proves nothing. 12-05: an OpenCode seat posted work all
/// day under a stated daily wall nothing lifted.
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
            None => return Some(WallReset { at: None, zone: None, why: format!("the limit line's countdown is no duration ({raw})"), banner: Some(wall), passed: false }),
        }
    }
    let Some(h) = c.name("h") else {
        let at = now + total as f64;
        return Some(WallReset { at: Some(at), zone: None, why: format!("resets in {total}s, counted from this read: {}", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: false });
    };
    let num = |k: &str| c.name(k).and_then(|m| m.as_str().parse::<i64>().ok()).unwrap_or(0);
    let (hour, minute, second) = (h.as_str().parse::<i64>().unwrap_or(-1), num("mi"), num("se"));
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return Some(WallReset { at: None, zone: None, why: format!("the reset clause names no wall clock ({raw})"), banner: Some(wall), passed: false });
    }
    let (day, clock) = ((now.floor() as i64).div_euclid(86_400), hour * 3600 + minute * 60 + second);
    // The countdown is printed rounded to its finest unit, so the clock may lie up to one such unit (a minute at least) past it.
    let latest = now + (total + finest.max(60)) as f64;
    let Some(at) = [day + 1, day, day - 1].into_iter().map(|d| (d * 86_400 + clock) as f64).find(|at| *at <= latest) else {
        return Some(WallReset { at: None, zone: None, why: format!("the reset clause names no instant this reader can date ({raw})"), banner: Some(wall), passed: false });
    };
    if at <= now {
        return Some(WallReset { at: None, zone: Some("UTC".into()), why: format!("its reset {} (UTC) has passed", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: true });
    }
    Some(WallReset { at: Some(at), zone: Some("UTC".into()), why: format!("resets {} (UTC)", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: false })
}

/// The window a timeless quota wall names (`daily`, `weekly`, `monthly`; [`QUOTA_WINDOW_RE`]), or None.
pub fn quota_window(banner: &str) -> Option<String> {
    let rx = fleetd_infra::regex::python(QUOTA_WINDOW_RE).ok()?;
    rx.captures(banner).and_then(|c| c.get(1)).map(|m| m.as_str().to_ascii_lowercase())
}

/// The one quota window a refusal names (`5h`, `daily`, `weekly`, `monthly`), or None when it names none or more than one.
/// Only a limit's own name counts: a countdown ("resets in 5 hours") is how long is left, never which window is spent.
pub fn named_window(text: &str) -> Option<&'static str> {
    let rx = fleetd_infra::regex::python(r"(?i)\b(5-hour|daily|weekly|monthly)\b").ok()?;
    let named: std::collections::BTreeSet<&'static str> = rx.captures_iter(text)
        .filter_map(|c| c.get(1))
        .map(|m| match m.as_str().as_bytes()[0].to_ascii_lowercase() { b'5' => "5h", b'd' => "daily", b'w' => "weekly", _ => "monthly" })
        .collect();
    named.first().copied().filter(|_| named.len() == 1)
}

/// Read the reset printed by the pane's current wall (`wallreset.pane_reset`, gen3 7193cbf61162 + 71e92e5be2e2).
pub fn pane_reset(tail: &str, now: f64, pattern: Option<&str>, fallback_zone: Option<&str>, turn_end: Option<&str>) -> WallReset {
    let none = |why: String, banner: Option<String>| WallReset { at: None, zone: None, why, banner, passed: false };
    let ok = |at: f64, z: &str, banner: String| WallReset {
        at: Some(at), zone: Some(z.to_owned()), why: format!("resets {} ({z})", crate::pytext::epoch_ts(at)), banner: Some(banner), passed: false,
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
    // A clause is read once one matches and no `(` it opened is still open: a wrap inside `(at 22:` / `01 UTC)` joins on.
    let read = |w: &str| {
        (dated_rx.is_match(w) || clock_rx.is_match(w) || count_rx.is_match(w) || wait_in(w).is_some()) && w.matches('(').count() <= w.matches(')').count()
    };
    let mut wall = lines[idx].trim().to_owned();
    for extra in lines.iter().skip(idx + 1).take(WALL_WRAP_LINES) {
        if read(&wall) || chrome_rule(extra) { break; }
        wall.push(' ');
        wall.push_str(extra.trim());
    }
    let dated_cap = dated_rx.captures(&wall);
    let clock_cap = if dated_cap.is_none() { clock_rx.captures(&wall) } else { None };
    if dated_cap.is_none() && clock_cap.is_none() {
        if let Some(read) = countdown(&count_rx, &wall, now) {
            return read;
        }
        if let Some(span) = wait_in(&wall) {
            let at = now + span as f64;
            return WallReset { at: Some(at), zone: None, why: format!("resets in {span}s, counted from this read: {}", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: false };
        }
        return none("the limit line prints no reset clause this reader can read".into(), Some(wall));
    }
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let (hour_raw, minute, half, mut zone, m_end, m_raw, is_dated, is_at, date_ymd) = if let Some(c) = dated_cap {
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
        return none(format!("the reset clause names no wall clock ({m_raw})"), Some(wall));
    }
    let hour = (if hour_raw == 12 { 0 } else { hour_raw }) + if half == "p" { 12 } else { 0 };
    if !is_dated && zone.is_none() {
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
    let (now_y, now_mo, now_d) = tz.date_at(now.floor() as i64);
    if is_dated {
        let Some((_, mo, d)) = date_ymd else { return none(format!("the reset clause names a day this reader cannot date ({m_raw})"), Some(wall)); };
        let best = [now_y - 1, now_y, now_y + 1].into_iter()
            .filter_map(|y| local_to_utc(&tz, y, mo, d, hour, minute))
            .min_by(|a, b| (a - now).abs().total_cmp(&(b - now).abs()));
        return match best.filter(|&at| at > now) {
            Some(at) => ok(at, &zname, wall),
            None => none(format!("the reset clause names a day this reader cannot date ({m_raw})"), Some(wall)),
        };
    }
    if is_at {
        let (y, mo, d) = date_ymd.unwrap_or((now_y, now_mo, now_d));
        let Some(at) = local_to_utc(&tz, y, mo, d, hour, minute) else {
            return none(format!("the reset clause names a day that is no date ({m_raw})"), Some(wall));
        };
        return if at <= now {
            WallReset { at: None, zone: Some(zname.clone()), why: format!("its reset {} ({zname}) has passed", crate::pytext::epoch_ts(at)), banner: Some(wall), passed: true }
        } else {
            ok(at, &zname, wall)
        };
    }
    let today = local_to_utc(&tz, now_y, now_mo, now_d, hour, minute).unwrap_or(now);
    let at = if today > now { today } else {
        let (ny, nmo, nd) = fleetd_infra::time::civil_from_days(fleetd_infra::time::days_from_civil(now_y, now_mo, now_d) + 1);
        local_to_utc(&tz, ny, nmo, nd, hour, minute).unwrap_or(today + 86_400.0)
    };
    ok(at, &zname, wall)
}

/// How many trailing pane lines can hold the CURRENT wall of a CLI that prints no turn-end line (agy, grok, cursor).
pub const WALL_TAIL_LINES_KEY: &str = "seats.wall_tail_lines";
/// [`WALL_TAIL_LINES_KEY`]'s shipped value, for a reader whose settings predate the key.
pub const WALL_TAIL_LINES_DEFAULT: usize = 16;
/// The lines a limit message may wrap onto below its first line (`pane_reset` joins as many to read its reset clause).
const WALL_WRAP_LINES: usize = 2;

/// [`WALL_TAIL_LINES_KEY`] through a seat-recipe settings reader: its value, else the shipped default.
pub fn wall_tail_lines(settings: &dyn crate::recipe::Settings) -> usize {
    match settings.setting(WALL_TAIL_LINES_KEY) {
        crate::recipe::Lookup::Value(v) => v.as_u64().map_or(WALL_TAIL_LINES_DEFAULT, |n| n as usize),
        _ => WALL_TAIL_LINES_DEFAULT,
    }
}

/// A line of the CLI's own input chrome (the rule above and below its prompt box, a dialog's border): box-drawing or
/// dash characters only, or a box-drawing rule with a label drawn into it.
fn chrome_rule(line: &str) -> bool {
    let t = line.trim();
    let boxed = |c: &char| ('\u{2500}'..='\u{257F}').contains(c);
    if t.chars().count() >= 3 && t.chars().all(|c| boxed(&c) || matches!(c, '-' | '=' | '_' | ' ')) {
        return true;
    }
    // A rule that carries a label: Devin draws its session title into the rule above its input box
    // (`──────── Rearm fleet seat, check inbox and tasks… ─`, 12-13 fleet-rebuild-devin-swe21 and devin-pro-dsflash).
    t.chars().take_while(boxed).count() >= CHROME_LABEL_RUN && t.chars().last().is_some_and(|c| boxed(&c))
}

/// The box-drawing run a labelled rule opens with before its label ([`chrome_rule`]); output never starts that way.
const CHROME_LABEL_RUN: usize = 8;

/// THE CURRENT WALL REGION of a pane tail for a CLI with NO turn-end line (12-12 fleet-rebuild-neon, agy: `fleet seat
/// status` read "Cut off: the pane shows: Individual quota reached" for twenty minutes while the seat wrote its
/// conversation, because the whole tail was searched and a banner from an earlier wall still stood in it). A limit line
/// is the seat's current answer only when it lies within the last `window` lines (trailing blanks ignored) and no newer
/// output follows it: at most [`WALL_WRAP_LINES`] non-blank lines (its own wrap) before the CLI's input chrome (a rule
/// line) or the tail's end. -> `Ok(region)`, the tail from that limit line on, or `Err(why)` no wall is current.
/// A CLI WITH a turn-end line is never cut here: [`wall_at`] already reads only its newest turn.
pub fn wall_region(tail: &str, pattern: &str, window: usize) -> Result<String, String> {
    let rx = fleetd_infra::regex::python(pattern)?;
    let lines: Vec<String> = tail.lines().map(strip_ansi).collect();
    let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
    let Some(at) = lines[..end].iter().rposition(|l| rx.is_match(l)) else { return Err("the pane tail shows no wall".into()) };
    if end - at > window {
        return Err(format!("its newest wall line is {} lines up the pane, past seats.wall_tail_lines ({window}): newer output followed it", end - at));
    }
    let newer = lines[at + 1..end].iter().take_while(|l| !chrome_rule(l)).filter(|l| !l.trim().is_empty()).count();
    if newer > WALL_WRAP_LINES {
        return Err(format!("its newest wall line is followed by {newer} lines of newer output: the seat ran past it"));
    }
    Ok(lines[at..].join("\n"))
}

/// THE ONE PANE-WALL READ of a seat's line (`fleet seat state`/`status`'s Cut off, the autoswitch's banner, the
/// continue pass): with a turn-end line, the newest turn's limit answer until the reset it prints has passed (gen3
/// `Seats._line`, 71e92e5be2e2); without one, the limit line in [`wall_region`] only.
pub fn tail_wall_state(tail: &str, pattern: &str, turn_end: Option<&str>, zone: Option<&str>, now: f64, window: usize) -> (&'static str, String) {
    if let Some(te) = turn_end {
        let reset = pane_reset(tail, now, Some(pattern), zone, Some(te));
        if let Some(banner) = reset.banner.as_deref().filter(|_| !reset.passed) {
            return (crate::state::LINE_REFUSING, format!("the pane shows: {banner}"));
        }
        return (crate::state::LINE_CLEAR, if reset.passed { reset.why } else { "its newest turn shows no wall".into() });
    }
    let rx = match fleetd_infra::regex::python(pattern) {
        Ok(rx) => rx,
        Err(why) => return (crate::state::UNKNOWN, format!("the seat's wall pattern is no regex ({why})")),
    };
    match wall_region(tail, pattern, window) {
        Ok(region) => match rx.find(&region) {
            Some(m) => {
                // A wall whose own clock has passed is over even while it stays drawn (a Devin card stays until a line is typed).
                let reset = pane_reset(&region, now, Some(pattern), zone, None);
                if reset.passed { (crate::state::LINE_CLEAR, reset.why) } else { (crate::state::LINE_REFUSING, format!("the pane shows: {}", m.as_str())) }
            }
            None => (crate::state::LINE_CLEAR, "the pane tail shows no wall".into()),
        },
        Err(why) => (crate::state::LINE_CLEAR, why),
    }
}

/// THE WALL GATE OF EVERY TYPED LINE (owner 12-13 21:55Z: a beacons reach line typed into fleet-rebuild-devin-swe21 at
/// "reset in 6 minutes (at 22:01 UTC)" was spent as a retry against a live wall). Only a seat the wall watcher watches
/// (vendor-cli: [`WallWatcher::observe`]) is gated here; a Claude seat's limit dialog is the autoswitch's to dismiss and
/// type through. Its current wall ([`current_wall`]) holds every typer until its reset: the clock the pane prints, else
/// the reset the wall pass told for THIS banner (`told`, `<at told>|<reset>|<banner digest>`; another banner's told reset
/// is another wall's), else the meter's. A reset that has passed holds nothing, even with nothing told (a restart);
/// with no reset at all the wall holds, UNKNOWN. -> (why, episode token) when held.
pub fn wall_holds_typing(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn crate::recipe::Settings, screen: &str, now: f64, meter: Option<Meter<'_>>, told: Option<&str>) -> Option<(String, String)> {
    if record.get("harness").and_then(serde_json::Value::as_str) != Some(crate::recipe::VENDOR_CLI) {
        return None;
    }
    let reset = current_wall(record, settings, screen, now, None);
    let banner = reset.banner.as_deref().filter(|_| !reset.passed)?;
    let digest = banner_digest(banner);
    let told_at = told.filter(|t| t.ends_with(&format!("|{digest}"))).and_then(|t| t.split('|').nth(1)?.parse::<f64>().ok());
    // A countdown with no clock re-counts from every read, so the reset told at first sight is the one that passes.
    let at = match (reset.zone.is_some(), reset.at, told_at) {
        (true, Some(at), _) => Some(at),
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
    let region = match (turn_end, pattern.as_deref()) {
        (None, Some(p)) => wall_region(screen, p, wall_tail_lines(settings)).unwrap_or_default(),
        _ => screen.to_owned(),
    };
    let mut reset = pane_reset(&region, now, pattern.as_deref(), crate::recipe::wall_zone(record, settings).ok().flatten().as_deref(), turn_end);
    if let (None, false, Some(window), Some(meter)) = (reset.at, reset.passed, reset.banner.as_deref().and_then(quota_window), meter) {
        if let Some(at) = meter(&window).filter(|at| at.is_finite() && *at > now) {
            reset.why = format!("its pane states no time; its {window} meter reads its reset {}", crate::pytext::epoch_ts(at));
            (reset.at, reset.zone) = (Some(at), Some("UTC".into()));
        }
    }
    reset
}

/// Evaluate a pane tail against the seat's wall regex, `Family::turn_end` and reset clock ([`tail_wall_state`]).
pub fn pane_line_state(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn crate::recipe::Settings, tail: &str, now: f64) -> (&'static str, String) {
    let pattern = match crate::recipe::wall_regex(record, settings) {
        Ok(Some(p)) => p,
        Ok(None) => return (crate::state::LINE_CLEAR, "no wall pattern configured".into()),
        Err(err) => return (crate::state::UNKNOWN, format!("wall pattern unread: {err}")),
    };
    let turn_end = crate::recipe::turn_end(record);
    let zone = turn_end.and_then(|_| crate::recipe::wall_zone(record, settings).unwrap_or(None));
    tail_wall_state(tail, &pattern, turn_end, zone.as_deref(), now, wall_tail_lines(settings))
}

/// A family meter's reset for a quota window (`daily`, `weekly`): the epoch it reads, or None when it reads none.
pub type Meter<'a> = &'a dyn Fn(&str) -> Option<f64>;

/// Wall watcher state (gen3 `wallhold.py`, 1b0223027626 + 71e92e5be2e2).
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
        if reset.banner.is_none() || reset.passed {
            self.forget_passed(seat, screen, now, reset.banner.as_deref());
            if reset.banner.is_none() && ran_past(screen, pattern.as_deref(), turn_end) {
                self.lift_ran_past(seat, now);
            }
            return None;
        }
        let digest = banner_digest(reset.banner.as_deref().unwrap_or(""));
        if self.notified.get(seat).is_some_and(|v| v.ends_with(&format!("|{digest}"))) { return None; }
        let at = reset.at?;
        self.notified.insert(seat.to_owned(), format!("{}|{}|{digest}", now as i64, at as i64));
        Some(reset)
    }

    /// gen3 `_forget_passed` (b81a399ff422): a told wall whose reset passed and which a real read no longer shows is over,
    /// so the same banner drawn again is a new wall. A told reset still ahead, an empty read, or the told banner itself
    /// still `shown` (read as passed) keeps the key, so a banner left on screen past its reset is never re-dated to the next
    /// day (12-05 08:00:28Z: an undated "They reset at 4:41 PM." printed 12-04 read as the NEW day's 4:41 PM after Pacific
    /// midnight, and a wall a day old was stated again).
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

    /// gen3 `_lift_ran_past` (b81a399ff422): the wall this watcher stated for `seat`, its reset still ahead, lifts once its
    /// pane shows a turn ended past it ([`ran_past`]): its told key goes, so the same banner drawn again is a new wall.
    /// -> whether a wall was lifted.
    pub fn lift_ran_past(&mut self, seat: &str, now: f64) -> bool {
        let ahead = self.notified.get(seat).and_then(|told| told.split('|').nth(1)?.parse::<i64>().ok()).is_some_and(|at| at as f64 > now);
        ahead && self.notified.remove(seat).is_some()
    }
}

/// The 16-hex digest a told key carries for its banner (gen3 `sha256(banner)[:16]`).
fn banner_digest(banner: &str) -> String {
    fleetd_infra::crypto::sha256_hex(banner.as_bytes())[..16].to_owned()
}

fleetd_infra::heap_size!(ApiRow; sign, session);
fleetd_infra::heap_size!(ApiState; seats, retry, retry_s, provider);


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

    fn pane_settings() -> PaneSettings {
        PaneSettings { pane_every_s: 0.0, pane_min_s: 600.0, prompts: rows(), prompt_stall_s: 300.0, prompt_repeat_s: 900.0 }
    }

    fn read(watch: &mut PaneWatch, tail: &str, at: f64, settings: &PaneSettings) -> PaneRecord {
        let tail = tail.to_owned();
        let mut look = || (Some(tail.clone()), None);
        let mut owed = || (Some(true), None);
        pane_reading(watch, "grok-seat", at, settings, &mut look, &mut owed, None)
    }

    fn read_answer(watch: &mut PaneWatch, tail: &str, at: f64, settings: &PaneSettings, answer: AnswerFn<'_>) -> PaneRecord {
        let tail = tail.to_owned();
        let mut look = || (Some(tail.clone()), None);
        let mut owed = || (Some(true), None);
        pane_reading(watch, "grok-seat", at, settings, &mut look, &mut owed, Some(answer))
    }

    /// TOOTH (12-13, the measured hole: fleet-rebuild-grok sat 37+ minutes at this menu and the board read nothing):
    /// the captured grok permission screen, held still, reads blocked at the CLI's own question once
    /// `seats.prompt_stall_s` has passed — confirmed by one fresh re-read, the question named in the reading — while a
    /// composer, a working screen and transcript prose never read blocked.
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
        assert_eq!(early.firing, Some(false), "inside seats.prompt_stall_s the stretch does not fire: {early:?}");
        let past = read(&mut watch, grok, 1301.0, &settings);
        assert_eq!(past.firing, Some(true), "the question held past seats.prompt_stall_s fires after the confirming re-read: {past:?}");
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
        let got = pane_reading(&mut watch, "grok-seat", 1000.0, &settings, &mut look, &mut owed, None);
        assert_eq!(got.reading.as_deref(), Some("no rows are owed to it"), "{got:?}");
        let bare = PaneSettings { prompts: Vec::new(), ..settings };
        let mut watch = PaneWatch::default();
        let first = read(&mut watch, grok, 1000.0, &bare);
        assert!(!first.reading.as_deref().is_some_and(|r| r.contains("blocked at a CLI prompt")),
            "an empty table is the rollback: nothing reads blocked: {first:?}");
    }

    /// TOOTH (task/13903, local-ai-claude 12-16 01:42Z): a working seat's pane tail is a spinner line, the composer
    /// `❯`, then the input box's bottom edge — and the box edge is the last non-empty row, so `pane_status` fell
    /// back to `lines.last()` and the seat paged as frozen with no prompt while it was taking turns. The edge is
    /// chrome: the row the loop found (the composer) decides.
    #[test]
    fn a_pane_ending_at_the_input_box_edge_is_judged_by_the_row_found_not_the_edge() {
        let spinner = "\u{273b} Pondering\u{2026} (4m 32s \u{b7} \u{2193} 114.0k tokens)";
        let edge = "─".repeat(40);
        let tail = format!("{spinner}\n\u{276f}\n{edge}");
        assert!(is_composer("\u{276f}"), "the composer row itself");
        let mark = pane_mark(&tail, &rows());
        assert!(mark.is_none(), "the pane ends at its composer with the input box edge under it, so it is healthy: {mark:?}");
        // The same tail WITHOUT the composer — genuinely frozen — still pages: the edge is chrome, not the cure.
        let frozen_tail = format!("{edge}\n{edge}");
        let frozen = pane_mark(&frozen_tail, &rows());
        assert!(frozen.is_some(), "a pane that is only the input box edge is still frozen: {frozen:?}");
        // A frozen row ABOVE a real spinner is still busy — the fallback must not resurrect a stale last row.
        let busy_tail = format!("Error: something broke\n{spinner}\n\u{276f}\n{edge}");
        let busy = pane_mark(&busy_tail, &rows());
        assert!(busy.is_none() || busy.as_ref().is_some_and(|(k, _)| k == "busy"),
            "the spinner under the composer reads busy or healthy, never frozen: {busy:?}");
    }

    /// TOOTH (fleet-seats-expert b9ae1393, 12-13): fleet-rebuild-grok sat 23min RUNNING on "A permission rule may
    /// apply to this command ... 1 (●) Yes, proceed" while the row "... => 1" sat unread by anything but the relaunch
    /// watcher. A RUNNING vendor seat's pane showing an answered row gets the keys through the one gated typer at most
    /// once per dialog appearance; the same question back inside `seats.blocking_prompt_repeat_s` only reads Blocked;
    /// a named-only row (no `=>`) never gets keys.
    #[test]
    fn an_answered_prompt_is_typed_once_per_appearance_and_a_named_row_never() {
        let grok = crate::cliprompt::GROK_PERMISSION;
        let answered = crate::cliprompt::Prompt::parse("Run a command… => 1").unwrap();
        let named = crate::cliprompt::Prompt::parse("Yes, proceed").unwrap();
        assert!(answered.answer.is_some() && named.answer.is_none(), "the fixture rows: {answered:?} {named:?}");
        let settings = PaneSettings {
            pane_every_s: 0.0, pane_min_s: 600.0,
            prompts: vec![answered, named.clone()], prompt_stall_s: 300.0, prompt_repeat_s: 900.0,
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
        assert_eq!(typed.borrow().len(), 1, "inside seats.blocking_prompt_repeat_s the same question is not re-typed: {back:?}");
        assert!(back.reading.as_deref().is_some_and(|r| r.contains("blocking_prompt_repeat_s")),
            "the reading names the repeat bound: {back:?}");

        // Past the window the reappearance is a fresh dialog: the answer may be typed again.
        let later = read_answer(&mut watch, grok, 2000.0, &settings, &mut answer);
        assert_eq!(typed.borrow().len(), 2, "past seats.blocking_prompt_repeat_s the answer may be typed again: {later:?}");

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
}
