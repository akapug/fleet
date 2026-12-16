//! Checked UTC timestamps for storage and monotonic deadlines for elapsed time.
//!
//! Source map: Gen3 `b0f0e5a84707`'s `fleetd-chat/src/ptime.rs` writes UTC
//! dates and whole-second `Z` timestamps. `fleetd/pk.py::parse_ts_epoch` reads
//! authored date/minute/second forms and the observed `T24:00` end-of-day form.
//! `fleetd-settings/src/timed.rs` and `fleetd-bin/src/cli_landlease.rs` read
//! fractional and numeric-offset inputs. Gen5 Duty 11 `c93298cd1c27`'s
//! `fleetd-store/src/time.rs` reads date-only, space/`T`, naive UTC, fractions,
//! and coloned or compact minute offsets; it writes whole-second `Z` timestamps.
//! Named zones (`Zone`) read the system's TZif files (RFC 8536, version 2+ body) and their POSIX TZ footer, as gen3's
//! `fleetd-core/src/tzif.rs` did; which zone and which zoneinfo directory are the caller's settings. Relative `--until`
//! grammars and HTTP dates stay with callers.

use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod age;
pub use age::{age_dh, age_hm, age_m_dh, age_m_hm, ago_words, pk_span, span_hours, state_age, WholeSeconds};

const DAY: i64 = 86_400;
const MIN_UNIX_SECONDS: i64 = -62_135_596_800; // 0001-01-01T00:00:00Z
const MAX_UNIX_SECONDS: i64 = 253_402_300_799; // 9999-12-31T23:59:59Z
const NANOS_PER_SECOND: u32 = 1_000_000_000;

/// A UTC instant in years 0001–9999 on the proleptic Gregorian calendar.
/// Uses Unix time (no leap seconds) with nanosecond precision. Ordering is by instant.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UtcTimestamp {
    seconds: i64,
    nanos: u32,
}

impl UtcTimestamp {
    /// `seconds` is the floor of the Unix timestamp, even before the epoch;
    /// `nanos` is the nonnegative fraction within that second.
    pub fn from_unix_parts(seconds: i64, nanos: u32) -> Option<Self> {
        ((MIN_UNIX_SECONDS..=MAX_UNIX_SECONDS).contains(&seconds) && nanos < NANOS_PER_SECOND)
            .then_some(Self { seconds, nanos })
    }

    /// Convert a wall-clock sample without silently replacing errors with the epoch.
    pub fn from_system_time(time: SystemTime) -> Option<Self> {
        match time.duration_since(UNIX_EPOCH) {
            Ok(delta) => {
                Self::from_unix_parts(i64::try_from(delta.as_secs()).ok()?, delta.subsec_nanos())
            }
            Err(err) => {
                let delta = err.duration();
                let seconds = -i64::try_from(delta.as_secs()).ok()?;
                let nanos = delta.subsec_nanos();
                if nanos == 0 {
                    Self::from_unix_parts(seconds, 0)
                } else {
                    Self::from_unix_parts(seconds - 1, NANOS_PER_SECOND - nanos)
                }
            }
        }
    }

    /// Floor Unix seconds and a positive fraction in nanoseconds (zero at whole seconds).
    pub fn unix_parts(self) -> (i64, u32) {
        (self.seconds, self.nanos)
    }

    /// Parse `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)` (also `t`/`z`).
    /// The fraction has 1–9 digits. Leap seconds and results outside the UTC
    /// range are rejected. `-00:00` identifies the UTC instant; offset metadata
    /// is not retained.
    pub fn parse_rfc3339(text: &str) -> Option<Self> {
        parse(text.as_bytes(), false)
    }

    /// Parse Fleet's legacy ISO spellings as well as RFC3339: trim surrounding
    /// whitespace, accept `YYYY-MM-DD` or `YYYYMMDD` (midnight with optional
    /// `Z`), a space separator, optional seconds/zone (default zero/UTC), and
    /// numeric offsets `±HH`, `±HHMM`, `±HHMMSS`, or `±HH:MM:SS`.
    /// `T24:00[:00][Z]` means the next midnight. Fractions require seconds;
    /// no local timezone is ever consulted.
    pub fn parse_iso_utc(text: &str) -> Option<Self> {
        parse(text.trim().as_bytes(), true)
    }

    /// Wall time now, or None for a clock outside years 0001-9999.
    pub fn now() -> Option<Self> {
        Self::from_system_time(SystemTime::now())
    }

    /// Unix seconds as a float (callers that keep gen3's float timestamps).
    pub fn as_unix_f64(self) -> f64 {
        self.seconds as f64 + f64::from(self.nanos) / f64::from(NANOS_PER_SECOND)
    }

    /// Format just the UTC calendar date.
    pub fn format_utc_date(self) -> String {
        let (y, m, d) = civil_from_days(self.seconds.div_euclid(DAY));
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// Format the containing UTC second as `YYYY-MM-DDTHH:MM:SSZ`.
    /// Use `Display` when the fraction must be preserved.
    pub fn format_utc_seconds(self) -> String {
        Self { nanos: 0, ..self }.to_string()
    }

    /// Read back exactly what [`Self::format_utc_seconds`] writes, `YYYY-MM-DDTHH:MM:SSZ`: 20 bytes, uppercase `T` and
    /// `Z`, no fraction, no offset, a real calendar day, no leap second; anything else is None (UNKNOWN, never zero).
    /// Stricter than gen3 pk.py's strptime reader below, which keeps one-digit fields and lowercase letters.
    pub fn parse_utc_seconds(text: &str) -> Option<Self> {
        let b = text.as_bytes();
        (b.len() == 20 && b[10] == b'T' && b[19] == b'Z').then(|| parse(b, false)).flatten()
    }
}

/// Canonical UTC RFC3339: uppercase `T` and `Z`, and no trailing fractional zeros.
impl fmt::Display for UtcTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        civil_seconds(f, self.seconds)?;
        if self.nanos != 0 {
            let (mut frac, mut width) = (self.nanos, 9);
            while frac % 10 == 0 {
                frac /= 10;
                width -= 1;
            }
            write!(f, ".{frac:0width$}")?;
        }
        f.write_str("Z")
    }
}

/// The UTC second `seconds` falls in as `YYYY-MM-DDTHH:MM:SS`, for any i64: the one place a stamp's clock is spelled.
fn civil_seconds(out: &mut impl fmt::Write, seconds: i64) -> fmt::Result {
    let (y, m, d) = civil_from_days(seconds.div_euclid(DAY));
    let s = seconds.rem_euclid(DAY);
    write!(out, "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// gen3 `pk.epoch_ts` (fleetd/pk.py:98, `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))`): the whole-second
/// UTC stamp Fleet writes, `2026-12-03T12:34:56Z`. Total over i64, as gmtime is: a year past 9999 prints every digit
/// (`10000-01-01T00:00:00Z`). A year before 1000 pads to four digits where gen3's strftime does not (`1-01-01...`).
/// A caller holding float seconds floors them first, as gmtime does (`epoch.floor() as i64`); a caller whose range is
/// narrower (years 0001-9999, say) checks it before calling. [`UtcTimestamp::format_utc_seconds`] writes these bytes.
pub fn epoch_ts(seconds: i64) -> String {
    let mut out = String::with_capacity(20);
    let _ = civil_seconds(&mut out, seconds);
    out.push('Z');
    out
}

/// [`epoch_ts`] of float seconds, floored as gmtime floors them (`1.999` and `-0.5` fall in seconds 1 and -1). NaN reads
/// as second 0 and an infinity saturates (`as i64`); a caller that must refuse those checks before calling.
pub fn epoch_ts_f64(epoch: f64) -> String {
    epoch_ts(epoch.floor() as i64)
}

/// Upper bound (one year) for a relative [`Duration`] converted from `f64` seconds that may come from a
/// setting, a file, or a vendor. Small enough that `Instant::now() + d` and `SystemTime::now() + d` stay
/// inside every platform's range.
pub const MAX_DURATION_S: f64 = 86_400.0 * 365.0;

/// Upper bound (9999-12-31T23:59:59Z) for epoch seconds added to [`UNIX_EPOCH`]: the largest span
/// [`UtcTimestamp`] and every platform `SystemTime` represent.
pub const MAX_EPOCH_S: f64 = 253_402_300_799.0;

/// [`Duration`] from seconds that may be hostile. The values `Duration::from_secs_f64` panics on —
/// NaN, negative, infinite, or beyond [`MAX_DURATION_S`] — clamp instead: non-positive or NaN read as
/// [`Duration::ZERO`], larger finite values as the bound. A compile-time constant keeps
/// `Duration::from_secs_f64`; the `duration-secs-f64` check refuses a new raw call on a non-constant
/// argument.
pub fn safe_duration_secs(secs: f64) -> Duration {
    if secs.is_nan() || secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(secs.min(MAX_DURATION_S)) // duration-secs-f64-allow: bounded by MAX_DURATION_S on the line above
    }
}

/// [`SystemTime`] at `epoch_s` seconds since [`UNIX_EPOCH`] from an external source: non-finite or
/// non-positive reads as the epoch itself, larger values clamp to [`MAX_EPOCH_S`], and the add is
/// checked so no input can panic `UNIX_EPOCH + d`.
pub fn safe_system_time(epoch_s: f64) -> SystemTime {
    if !epoch_s.is_finite() || epoch_s <= 0.0 {
        return UNIX_EPOCH;
    }
    UNIX_EPOCH
        .checked_add(Duration::from_secs_f64(epoch_s.min(MAX_EPOCH_S))) // duration-secs-f64-allow: bounded by MAX_EPOCH_S and checked_add'd
        .unwrap_or(UNIX_EPOCH)
}

fn digits(bytes: &[u8]) -> Option<i64> {
    bytes.iter().try_fold(0, |n, &b| {
        b.is_ascii_digit().then(|| n * 10 + i64::from(b - b'0'))
    })
}

fn parse(bytes: &[u8], legacy: bool) -> Option<UtcTimestamp> {
    let (year, month, day, tail) = match bytes {
        [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2, tail @ ..] => {
            ([*y1, *y2, *y3, *y4], [*m1, *m2], [*d1, *d2], tail)
        }
        [y1, y2, y3, y4, m1, m2, d1, d2, tail @ ..] if legacy => {
            ([*y1, *y2, *y3, *y4], [*m1, *m2], [*d1, *d2], tail)
        }
        _ => return None,
    };
    let (year, month, day) = (digits(&year)?, digits(&month)?, digits(&day)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let limit = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        _ => return None,
    };
    if year == 0 || !(1..=limit).contains(&day) {
        return None;
    }
    let base = days_from_civil(year, month, day) * DAY;
    let [sep, h1, h2, b':', m1, m2, tail @ ..] = tail else {
        return if legacy && matches!(tail, [] | [b'Z' | b'z']) {
            UtcTimestamp::from_unix_parts(base, 0)
        } else {
            None
        };
    };
    if !matches!(sep, b'T' | b't') && !(legacy && *sep == b' ') {
        return None;
    }
    let hour = digits(&[*h1, *h2])?;
    let minute = digits(&[*m1, *m2])?;
    let (second, tail, has_seconds) = match tail {
        [b':', s1, s2, tail @ ..] => (digits(&[*s1, *s2])?, tail, true),
        _ if legacy => (0, tail, false),
        _ => return None,
    };
    if hour == 24
        && legacy
        && *sep == b'T'
        && minute == 0
        && second == 0
        && matches!(tail, [] | [b'Z' | b'z'])
    {
        return UtcTimestamp::from_unix_parts(base + DAY, 0);
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let (nanos, zone) = if let [b'.', fraction @ ..] = tail {
        let len = fraction
            .iter()
            .take(10)
            .take_while(|b| b.is_ascii_digit())
            .count();
        if !has_seconds || !(1..=9).contains(&len) {
            return None;
        }
        let nanos = digits(&fraction[..len])? as u32 * 10_u32.pow(9 - len as u32);
        (nanos, &fraction[len..])
    } else {
        (0, tail)
    };
    let offset = match zone {
        [b'Z' | b'z'] => 0,
        [] if legacy => 0,
        [sign @ (b'+' | b'-'), offset @ ..] => {
            let offset = parse_offset(offset, legacy)?;
            if *sign == b'-' {
                -offset
            } else {
                offset
            }
        }
        _ => return None,
    };
    // The input fields are bounded; validate again after crossing a UTC date boundary.
    UtcTimestamp::from_unix_parts(base + hour * 3600 + minute * 60 + second - offset, nanos)
}

fn parse_offset(bytes: &[u8], legacy: bool) -> Option<i64> {
    let (hours, minutes, seconds) = match bytes {
        [h1, h2, b':', m1, m2] => ([*h1, *h2], [*m1, *m2], [b'0'; 2]),
        [h1, h2] if legacy => ([*h1, *h2], [b'0'; 2], [b'0'; 2]),
        [h1, h2, m1, m2] if legacy => ([*h1, *h2], [*m1, *m2], [b'0'; 2]),
        [h1, h2, m1, m2, s1, s2] | [h1, h2, b':', m1, m2, b':', s1, s2] if legacy => {
            ([*h1, *h2], [*m1, *m2], [*s1, *s2])
        }
        _ => return None,
    };
    let (h, m, s) = (digits(&hours)?, digits(&minutes)?, digits(&seconds)?);
    (h < 24 && m < 60 && s < 60).then_some(h * 3600 + m * 60 + s)
}

/// gen3 `pk.strict_ts_epoch` (fleetd/pk.py:102-114), `calendar.timegm(time.strptime(text, "%Y-%m-%dT%H:%M:%SZ"))`: one
/// written stamp as UTC epoch seconds, else None (an unreadable stamp is UNKNOWN, never zero). [`strptime_epoch`] with the
/// `Z` (either case) the format ends in.
pub fn strict_ts_epoch(text: &str) -> Option<f64> {
    strptime_epoch(text.strip_suffix(['Z', 'z'])?).map(|s| s as f64)
}

/// gen3 `calendar.timegm(time.strptime(text, "%Y-%m-%dT%H:%M:%S"))` (orca.py, moments.py, meeting.py and the other
/// readers of a stamp with its zone letter or fraction cut off first): UTC epoch seconds, else None. strptime's own
/// liberties are kept: `T` in either case, a one-digit month, day, hour, minute or second, a space-padded day or hour
/// (`2026-11- 5`, `T 1:`), and a leap second (`:60`, `:61`) added as timegm adds it. No strip, no fraction, no offset,
/// no date alone. ASCII digits only: Python's `\d` also takes other scripts' digits, which no writer emits.
pub fn strptime_epoch(text: &str) -> Option<i64> {
    strptime(text, 3)
}

/// gen3's `calendar.timegm(time.strptime(str(ts)[:19], "%Y-%m-%dT%H:%M:%S"))`: [`strptime_epoch`] over the first 19
/// characters of `text`, so a fraction, zone or tail after the seconds is never read.
pub fn strptime_head_epoch(text: &str) -> Option<i64> {
    let end = text.char_indices().nth(19).map_or(text.len(), |(at, _)| at);
    strptime_epoch(&text[..end])
}

/// gen3 `pk.parse_ts_epoch` (fleetd/pk.py:327-390): one Fleet timestamp as UTC epoch seconds, else None (UNKNOWN, never
/// zero). Surrounding whitespace and one trailing uppercase `Z` are stripped; then strptime's `%Y-%m-%dT%H:%M:%S`,
/// `%Y-%m-%dT%H:%M` or `%Y-%m-%d` (its fallback loop, with strptime's liberties: one-digit fields, lowercase `t`, a
/// leap second), or ISO 8601's end of day `YYYY-MM-DDT24:00[:00]`, the next midnight. Its `fromisoformat` fast path
/// reads nothing the loop and the end-of-day shape do not, so it has no arm here. No fraction, no offset, no space.
pub fn parse_ts_epoch(text: &str) -> Option<f64> {
    let stamp = text.trim();
    let stamp = stamp.strip_suffix('Z').unwrap_or(stamp);
    if let Some(day) = stamp.strip_suffix("T24:00:00").or_else(|| stamp.strip_suffix("T24:00")) {
        let (y, m, d) = parse_date(day)?;
        return UtcTimestamp::from_unix_parts((days_from_civil(y, m, d) + 1) * DAY, 0).map(UtcTimestamp::as_unix_f64);
    }
    [3, 2, 0].into_iter().find_map(|clock| strptime(stamp, clock)).map(|s| s as f64)
}

/// `calendar.timegm(time.strptime(text, fmt))` for fmt `%Y-%m-%d` then `T%H:%M:%S` (`clock` 3), `T%H:%M` (2) or
/// nothing (0).
fn strptime(text: &str, clock: usize) -> Option<i64> {
    // One field: `min..=max` ASCII digits, or (`padded`, strptime's %d and %H) one space then one digit.
    let num = |s: &str, min: usize, max: usize, padded: bool| -> Option<i64> {
        let s = match s.strip_prefix(' ') {
            Some(d) if padded && d.len() == 1 => d,
            Some(_) => return None,
            None => s,
        };
        ((min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
    };
    let (date, time) = if clock == 0 { (text, "") } else { text.split_once(['T', 't'])? };
    let (mut d, mut t) = (date.split('-'), time.split(':'));
    let (y, m, day) = (num(d.next()?, 4, 4, false)?, num(d.next()?, 1, 2, false)?, num(d.next()?, 1, 2, true)?);
    let mut hms = [0; 3];
    for (i, field) in hms.iter_mut().enumerate().take(clock) {
        *field = num(t.next()?, 1, 2, i == 0)?;
    }
    let [h, mi, s] = hms;
    if d.next().is_some() || (clock > 0 && t.next().is_some()) || y < 1 || !(1..=12).contains(&m) || day < 1 || h > 23 || mi > 59 || s > 61 {
        return None;
    }
    let days = days_from_civil(y, m, day);
    (civil_from_days(days) == (y, m, day)).then_some(days * DAY + h * 3600 + mi * 60 + s)
}

/// A strict `YYYY-MM-DD` calendar day that exists, years 0001-9999 (gen3 `date.fromisoformat` and its own round trip).
pub fn parse_date(text: &str) -> Option<(i64, i64, i64)> {
    let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2] = text.as_bytes() else {
        return None;
    };
    let (y, m, d) = (
        digits(&[*y1, *y2, *y3, *y4])?,
        digits(&[*m1, *m2])?,
        digits(&[*d1, *d2])?,
    );
    (y >= 1 && m >= 1 && d >= 1 && civil_from_days(days_from_civil(y, m, d)) == (y, m, d))
        .then_some((y, m, d))
}

// Howard Hinnant's Gregorian conversion, as in Gen3's `fleetd-core/src/tzif.rs`
// at b0f0e5a84707. The callers bound the civil year and epoch before entry.
/// Days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    y.div_euclid(400) * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn days_from_civil_i128(y: i64, m: i64, d: i64) -> i128 {
    let y = i128::from(y) - i128::from(m <= 2);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { i128::from(m) - 3 } else { i128::from(m) + 9 };
    let doy = (153 * mp + 2) / 5 + i128::from(d) - 1;
    y.div_euclid(400) * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The proleptic Gregorian date of a day count since 1970-01-01.
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = i128::from(days) + 719_468;
    let doe = z.rem_euclid(146_097) as i64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + (z.div_euclid(146_097) * 400) as i64;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m, d)
}

/// A named time zone: its transitions (UTC instant, offset east) and the POSIX rule past them.
#[derive(Clone, Debug)]
pub struct Zone {
    transitions: Vec<(i64, i64)>,
    /// Each transition's designation (`PDT`), beside `transitions`; the first type's is `first_abbr`.
    abbrs: Vec<String>,
    first: i64,
    first_abbr: String,
    rule: Option<Rule>,
}

/// A rule's date and local time: month, week (5 the last), weekday, seconds past midnight.
type When = (i64, i64, i64, i64);

/// A POSIX TZ rule: standard offset, and the daylight offset with its start and end (`Mm.w.d/time`), all east of UTC.
#[derive(Clone, Debug)]
struct Rule {
    std: i64,
    dst: Option<(i64, When, When)>,
    /// The standard and daylight designations the rule spells (`PST`, `PDT`); daylight is empty without a daylight part.
    names: (String, String),
}

impl Zone {
    /// The zone `time.localtime` reads: `$TZ` named (under /usr/share/zoneinfo), else /etc/localtime, else UTC.
    pub fn local() -> Zone {
        if let Some(name) = std::env::var("TZ").ok().filter(|n| !n.is_empty()) {
            let name = name.trim_start_matches(':');
            return Zone::load(std::path::Path::new("/usr/share/zoneinfo"), name).unwrap_or_else(|_| Zone::utc());
        }
        // fail-open-allow: /etc/localtime is the system's zone link, a symlink by design time.localtime follows; unread reads UTC as gen3's does
        Self::load_path(std::path::Path::new("/etc/localtime")).unwrap_or_else(|_| Self::utc())
    }

    pub fn utc() -> Zone {
        Zone {
            transitions: Vec::new(),
            abbrs: Vec::new(),
            first: 0,
            first_abbr: "UTC".to_owned(),
            rule: Some(Rule { std: 0, dst: None, names: ("UTC".to_owned(), String::new()) }),
        }
    }

    /// The zone `name` read from `<zoneinfo_dir>/<name>`, or why it did not load.
    pub fn load(zoneinfo_dir: &std::path::Path, name: &str) -> Result<Zone, String> {
        if name.is_empty()
            || name
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err(format!("{name:?} is no zone name"));
        }
        Self::load_path(&zoneinfo_dir.join(name))
    }

    fn load_path(path: &std::path::Path) -> Result<Zone, String> {
        use std::io::Read;
        const MAX_TZIF_BYTES: u64 = 1 << 20;
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(MAX_TZIF_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_TZIF_BYTES {
            return Err("TZif file exceeds size bound".to_owned());
        }
        Zone::parse(&bytes)
    }

    /// A TZif file (RFC 8536): its version 2+ body and footer.
    pub fn parse(b: &[u8]) -> Result<Zone, String> {
        let bad = || "not a TZif v2+ file".to_owned();
        let add = |a: usize, x: usize| a.checked_add(x).ok_or_else(bad);
        let mul = |a: usize, x: usize| a.checked_mul(x).ok_or_else(bad);
        // Big-endian fields: u32 counts, i32 offsets, i64 transition times.
        let be = |at: usize, n: usize| -> Result<i64, String> {
            let s = b.get(at..add(at, n)?).ok_or_else(bad)?;
            Ok(match n {
                4 => i64::from(i32::from_be_bytes(s.try_into().map_err(|_| bad())?)),
                _ => i64::from_be_bytes(s.try_into().map_err(|_| bad())?),
            })
        };
        if b.get(..4) != Some(b"TZif") || !matches!(b.get(4), Some(b'2'..=b'9')) {
            return Err(bad());
        }
        // Skip the version 1 body: its counts are at 20.., 6 x u32 (isut, isstd, leap, time, type, char).
        let counts = |at: usize| -> Result<[usize; 6], String> {
            let mut c = [0usize; 6];
            for (i, slot) in c.iter_mut().enumerate() {
                *slot = usize::try_from(be(add(at, 20 + 4 * i)?, 4)?).map_err(|_| bad())?;
            }
            Ok(c)
        };
        let v1 = counts(0)?;
        let v1_len = add(
            add(add(mul(v1[3], 5)?, mul(v1[4], 6)?)?, add(v1[5], mul(v1[2], 8)?)?)?,
            add(v1[1], v1[0])?,
        )?;
        let h = add(44, v1_len)?;
        if b.get(h..add(h, 4)?) != Some(b"TZif") {
            return Err(bad());
        }
        let [isut, isstd, leap, time, types, chars] = counts(h)?;
        let at = add(h, 44)?;
        let idx_at = add(at, mul(time, 8)?)?;
        let types_at = add(idx_at, time)?;
        let chars_at = add(types_at, mul(types, 6)?)?;
        let footer_at = add(
            add(add(chars_at, chars)?, mul(leap, 12)?)?,
            add(isstd, isut)?,
        )?;
        if footer_at > b.len() {
            return Err(bad());
        }
        let offset = |t: usize| be(types_at + 6 * t, 4);
        // A type's designation: the NUL-ended text at its index into the designation bytes after the type records.
        let abbr = |t: usize| -> String {
            let idx = b.get(types_at + 6 * t + 5).map_or(0, |i| usize::from(*i));
            let text = b.get(chars_at + idx..chars_at + chars).unwrap_or_default();
            let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
            String::from_utf8_lossy(&text[..end]).into_owned()
        };
        let mut transitions = Vec::with_capacity(time);
        let mut abbrs = Vec::with_capacity(time);
        for i in 0..time {
            let ty = usize::from(*b.get(idx_at + i).ok_or_else(bad)?);
            if ty >= types {
                return Err(bad());
            }
            transitions.push((be(at + 8 * i, 8)?, offset(ty)?));
            abbrs.push(abbr(ty));
        }
        let first = if types > 0 { offset(0)? } else { 0 };
        let first_abbr = if types > 0 { abbr(0) } else { String::new() };
        let footer = b
            .get(footer_at..)
            .and_then(|f| std::str::from_utf8(f).ok())
            .map(|f| f.trim_matches('\n').to_owned())
            .unwrap_or_default();
        Ok(Zone {
            transitions,
            abbrs,
            first,
            first_abbr,
            rule: Rule::parse(&footer),
        })
    }

    /// The designation in force at the Unix second `t` (`PDT`), as `time.strftime("%Z")` names it; empty when the file
    /// names none.
    pub fn abbr_at(&self, t: i64) -> String {
        let past_table = self.transitions.last().is_none_or(|(at, _)| t >= *at);
        if past_table {
            if let Some(rule) = &self.rule {
                return if rule.in_dst(t) { rule.names.1.clone() } else { rule.names.0.clone() };
            }
        }
        match self.transitions.partition_point(|(at, _)| *at <= t) {
            0 => self.first_abbr.clone(),
            n => self.abbrs.get(n - 1).cloned().unwrap_or_default(),
        }
    }

    /// Seconds east of UTC in force at the Unix second `t`.
    pub fn offset_at(&self, t: i64) -> i64 {
        let past_table = self.transitions.last().is_none_or(|(at, _)| t >= *at);
        if past_table {
            if let Some(rule) = &self.rule {
                return rule.offset_at(t);
            }
        }
        match self.transitions.partition_point(|(at, _)| *at <= t) {
            0 => self.first,
            n => self.transitions[n - 1].1,
        }
    }

    /// The Unix second the zone's wall clock `local` names (`local`: the wall time's seconds since 1970-01-01 00:00, read as
    /// if it were UTC), as Python's `datetime(..., tzinfo=ZoneInfo(zone)).timestamp()` reads it (fold=0): a wall time a
    /// spring-forward skips, or one a fall-back repeats, takes the offset in force BEFORE the transition, east or west.
    pub fn wall_to_utc(&self, local: i64) -> i64 {
        let guess = local.saturating_sub(self.offset_at(local));
        let (before, after) = (
            self.offset_at(guess.saturating_sub(DAY)),
            self.offset_at(guess.saturating_add(DAY)),
        );
        // A transition at T between the two: fold=0 reads `local` past it only once `local >= T + max(before, after)`.
        if before == after || self.offset_at(local.saturating_sub(before.max(after))) != after {
            local.saturating_sub(before)
        } else {
            local.saturating_sub(after)
        }
    }

    /// The zone's calendar date at the Unix second `t`.
    pub fn date_at(&self, t: i64) -> (i64, i64, i64) {
        let days =
            (i128::from(t) + i128::from(self.offset_at(t))).div_euclid(i128::from(DAY)) as i64;
        civil_from_days(days)
    }

    /// The Unix second the zone's day `(y, m, d)` ends: its next local midnight. None when that leaves years 0001-9999.
    pub fn day_end(&self, y: i64, m: i64, d: i64) -> Option<i64> {
        let local = i64::try_from((days_from_civil_i128(y, m, d) + 1) * i128::from(DAY)).ok()?;
        // The offset in force at that local midnight: guess with the offset a day before, then settle.
        let mut utc = local.checked_sub(self.offset_at(local.checked_sub(DAY)?))?;
        for _ in 0..2 {
            utc = local.checked_sub(self.offset_at(utc))?;
        }
        (MIN_UNIX_SECONDS..=MAX_UNIX_SECONDS)
            .contains(&utc)
            .then_some(utc)
    }
}

impl Rule {
    /// `STDoffset[DST[offset][,start[/time],end[/time]]]`, with names alphabetic or <quoted>. Only `Mm.w.d` dates; any other
    /// form reads as no rule (the table then answers alone).
    fn parse(s: &str) -> Option<Rule> {
        let mut rest = s;
        let name = |r: &mut &str| -> Option<String> {
            if let Some(q) = r.strip_prefix('<') {
                let end = q.find('>')?;
                let spelled = q[..end].to_owned();
                *r = &q[end + 1..];
                Some(spelled)
            } else {
                let n = r
                    .find(|c: char| !c.is_ascii_alphabetic())
                    .unwrap_or(r.len());
                if n < 3 {
                    return None;
                }
                let spelled = r[..n].to_owned();
                *r = &r[n..];
                Some(spelled)
            }
        };
        let std_name = name(&mut rest)?;
        let (west, r) = hms(rest)?;
        rest = r;
        let std = west.checked_neg()?;
        if rest.is_empty() {
            return Some(Rule { std, dst: None, names: (std_name, String::new()) });
        }
        let dst_name = name(&mut rest)?;
        let dst_off = match hms(rest) {
            Some((west, r)) if !rest.starts_with(',') => {
                rest = r;
                west.checked_neg()?
            }
            _ => std.checked_add(3600)?,
        };
        let part = |r: &str| -> Option<(When, usize)> {
            let r = r.strip_prefix(",M")?;
            let end = r.find(',').unwrap_or(r.len());
            let (date, time) = r[..end].split_once('/').unwrap_or((&r[..end], "2"));
            let mut f = date.split('.').map(|x| x.parse::<i64>().ok());
            let (m, w, d) = (f.next()??, f.next()??, f.next()??);
            if f.next().is_some()
                || !(1..=12).contains(&m)
                || !(1..=5).contains(&w)
                || !(0..=6).contains(&d)
            {
                return None;
            }
            let (at, left) = hms(time)?;
            left.is_empty().then_some(((m, w, d, at), end + 2))
        };
        let (start, used) = part(rest)?;
        let (end, end_used) = part(&rest[used..])?;
        if used + end_used != rest.len() {
            return None;
        }
        Some(Rule {
            std,
            dst: Some((dst_off, start, end)),
            names: (std_name, dst_name),
        })
    }

    fn offset_at(&self, t: i64) -> i64 {
        match self.dst {
            Some((dst, _, _)) if self.in_dst(t) => dst,
            _ => self.std,
        }
    }

    /// Whether the daylight part is in force at `t`.
    fn in_dst(&self, t: i64) -> bool {
        let Some((dst, start, end)) = self.dst else {
            return false;
        };
        let t128 = i128::from(t);
        let days = (t128 + i128::from(self.std)).div_euclid(i128::from(DAY)) as i64;
        let (year, _, _) = civil_from_days(days);
        // Start is in standard local time, end in daylight local time.
        let on = rule_day(year, start) + i128::from(start.3) - i128::from(self.std);
        let off = rule_day(year, end) + i128::from(end.3) - i128::from(dst);
        if on < off {
            t128 >= on && t128 < off
        } else {
            !(t128 >= off && t128 < on)
        }
    }
}

/// Local seconds since the epoch of the `Mm.w.d` day's midnight in `year` (week 5 is the last).
fn rule_day(year: i64, (m, w, d, _): When) -> i128 {
    let first = days_from_civil(year, m, 1);
    let weekday = (first + 4).rem_euclid(7);
    let mut day = first + (d - weekday).rem_euclid(7) + 7 * (w - 1);
    let next = if m == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, m + 1, 1)
    };
    while day >= next {
        day -= 7;
    }
    i128::from(day) * i128::from(DAY)
}

/// `[+-]hh[:mm[:ss]]` as seconds, and the rest of the text.
fn hms(s: &str) -> Option<(i64, &str)> {
    let (sign, body) = match s.as_bytes().first()? {
        b'-' => (-1i64, &s[1..]),
        b'+' => (1i64, &s[1..]),
        _ => (1i64, s),
    };
    let end = body
        .find(|c: char| !(c.is_ascii_digit() || c == ':'))
        .unwrap_or(body.len());
    if end == 0 {
        return None;
    }
    let mut total = 0i64;
    for (i, part) in body[..end].split(':').enumerate() {
        let &mult = [3600, 60, 1].get(i)?;
        let term = part.parse::<i64>().ok()?.checked_mul(mult)?;
        total = total.checked_add(term)?;
    }
    Some((total.checked_mul(sign)?, &body[end..]))
}

/// A process-local monotonic deadline, never constructed from wall time.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    /// Start a timeout now. An unrepresentable deadline is not an infinite wait.
    pub fn after(timeout: Duration) -> Option<Self> {
        Self::from_start(Instant::now(), timeout)
    }

    /// Start from a caller-sampled monotonic clock value.
    pub fn from_start(start: Instant, timeout: Duration) -> Option<Self> {
        start.checked_add(timeout).map(Self)
    }

    /// Pass the deadline to APIs such as the shared filesystem locks.
    pub fn instant(self) -> Instant {
        self.0
    }

    pub fn remaining(self) -> Duration {
        self.remaining_at(Instant::now())
    }

    /// The time left at `now`, saturating at zero at or after the deadline.
    pub fn remaining_at(self, now: Instant) -> Duration {
        self.0.saturating_duration_since(now)
    }

    pub fn is_expired(self) -> bool {
        self.is_expired_at(Instant::now())
    }

    /// An exact match is expired, including a zero timeout at its start.
    pub fn is_expired_at(self, now: Instant) -> bool {
        now >= self.0
    }
}

/// The CPU time the calling thread has run (`CLOCK_THREAD_CPUTIME_ID`): the clock a hosted rule's budget is kept on,
/// as gen3 `fleetd-rulehost/src/clock.rs` keeps it. A wall clock charges a rule for time its thread did not run (a CPU
/// quota's throttle, a preemption); this one moves only while the thread runs. `None` when it cannot be read: the
/// caller decides, never a silent zero.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "clock_gettime is a syscall std does not wrap; it writes one timespec through a valid out-pointer"
)]
pub fn thread_cpu() -> Option<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, exclusive out-pointer for the duration of the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(ts.tv_sec).ok()?,
        u32::try_from(ts.tv_nsec).ok()?,
    ))
}

/// No thread CPU clock off Linux: every caller sees it cannot be read.
#[cfg(not(target_os = "linux"))]
pub fn thread_cpu() -> Option<Duration> {
    None
}

/// `CLOCK_MONOTONIC` in seconds: the clock gen3's `time.monotonic()` reads on Linux, so a reading written beside a
/// wall-clock one is the number gen3 compares (fleetd/workread_claims.py `_now_mono`). An error when it cannot be read.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "clock_gettime is a syscall std does not wrap; it writes one timespec through a valid out-pointer"
)]
#[allow(
    clippy::useless_conversion,
    reason = "timespec fields are i64 on 64-bit Linux but time_t/c_long are narrower on 32-bit targets, so the widening stays"
)]
pub fn monotonic_s() -> Result<f64, String> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, exclusive out-pointer for the duration of the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return Err(format!("clock_gettime(CLOCK_MONOTONIC): {}", std::io::Error::last_os_error()));
    }
    seconds_of(i64::from(ts.tv_sec), i64::from(ts.tv_nsec))
}

/// No monotonic reading gen3 would share off Linux.
#[cfg(not(target_os = "linux"))]
pub fn monotonic_s() -> Result<f64, String> {
    Err("no CLOCK_MONOTONIC off Linux".into())
}

/// A timespec's seconds: a negative second or a nanosecond field out of [0, 1e9) is no reading the kernel gives, so it is
/// an error, never a number something is written from.
fn seconds_of(sec: i64, nsec: i64) -> Result<f64, String> {
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(format!("CLOCK_MONOTONIC read {sec} s {nsec} ns, out of range"));
    }
    Ok(sec as f64 + nsec as f64 / 1e9)
}

/// Wall-clock nanoseconds since `UNIX_EPOCH` for cache settle-window checks.
/// Under `test-support`, tests may shift this thread's (or an isolated `alone!()` process's) clock forward
/// via [`advance_test_clock`] / [`advance_test_clock_process`] so racy-clean `mtime`/`ctime` settle checks
/// execute deterministically without sleeping.
pub fn unix_now_ns() -> Option<i128> {
    let base = i128::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()?;
    #[cfg(any(test, feature = "test-support"))]
    {
        let tls = TEST_CLOCK_OFFSET_NS.with(std::cell::Cell::get);
        let proc_off = i128::from(PROCESS_TEST_CLOCK_OFFSET_NS.load(std::sync::atomic::Ordering::Relaxed));
        Some(base.saturating_add(tls).saturating_add(proc_off))
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        Some(base)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_CLOCK_OFFSET_NS: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
static PROCESS_TEST_CLOCK_OFFSET_NS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/test_clock.rs"]
#[doc(hidden)]
mod test_clock;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use test_clock::{
    ProcessTestClockGuard, TestClockGuard, advance_test_clock, advance_test_clock_process,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The resident panic class: a setting, file, or vendor hands `f64` seconds that
    /// `Duration::from_secs_f64` panics on. The shared converters clamp instead of dying.
    #[test]
    fn safe_duration_secs_never_panics_on_hostile_seconds() {
        for hostile in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, -0.0, 0.0, 1e300, MAX_DURATION_S * 2.0] {
            let _ = safe_duration_secs(hostile);
        }
        assert_eq!(safe_duration_secs(f64::NAN), Duration::ZERO);
        assert_eq!(safe_duration_secs(-42.5), Duration::ZERO);
        assert_eq!(safe_duration_secs(0.0), Duration::ZERO);
        assert_eq!(safe_duration_secs(2.5), Duration::from_secs_f64(2.5));
        assert_eq!(safe_duration_secs(f64::INFINITY), Duration::from_secs_f64(MAX_DURATION_S));
        assert_eq!(safe_duration_secs(1e300), Duration::from_secs_f64(MAX_DURATION_S));
    }

    #[test]
    fn safe_system_time_never_panics_on_hostile_epoch_seconds() {
        for hostile in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 0.0, 1e300] {
            let _ = safe_system_time(hostile);
        }
        assert_eq!(safe_system_time(f64::NAN), UNIX_EPOCH);
        assert_eq!(safe_system_time(-5.0), UNIX_EPOCH);
        assert_eq!(safe_system_time(1_700_000_000.0), UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        assert_eq!(safe_system_time(1e300), UNIX_EPOCH + Duration::from_secs_f64(MAX_EPOCH_S));
    }

    /// Each vector printed by gen3 `fleetd.pk.epoch_ts` (fleet-rebuild f7eed46d47, python3): whole seconds, both sides of
    /// the epoch, a leap day, 2^31, the last second of 9999 and the first of 10000; a float floors, as gmtime does.
    #[test]
    fn epoch_ts_writes_what_gen3_pk_epoch_ts_writes() {
        let whole: &[(i64, &str)] = &[
            (0, "1970-01-01T00:00:00Z"),
            (1, "1970-01-01T00:00:01Z"),
            (59, "1970-01-01T00:00:59Z"),
            (86_399, "1970-01-01T23:59:59Z"),
            (86_400, "1970-01-02T00:00:00Z"),
            (-1, "1969-12-31T23:59:59Z"),
            (-86_400, "1969-12-31T00:00:00Z"),
            (-86_401, "1969-12-30T23:59:59Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_796_295_290, "2026-12-03T10:54:50Z"),
            (1_796_731_814, "2026-12-08T12:10:14Z"),
            (2_147_483_648, "2038-01-19T03:14:08Z"),
            (253_402_300_799, "9999-12-31T23:59:59Z"),
            (253_402_300_800, "10000-01-01T00:00:00Z"),
            (-30_610_224_000, "1000-01-01T00:00:00Z"),
        ];
        for &(secs, want) in whole {
            assert_eq!(epoch_ts(secs), want, "epoch_ts({secs})");
            if let Some(t) = UtcTimestamp::from_unix_parts(secs, 0) {
                assert_eq!(t.format_utc_seconds(), want, "format_utc_seconds({secs})");
            }
        }
        for &(at, want) in &[(1.999, "1970-01-01T00:00:01Z"), (-0.5, "1969-12-31T23:59:59Z"), (-1.5, "1969-12-31T23:59:58Z"), (1_796_731_814.75, "2026-12-08T12:10:14Z")] {
            assert_eq!(epoch_ts(f64::floor(at) as i64), want, "epoch_ts({at})");
        }
        // Where the spellings part: gen3's strftime prints year 1 as `1-01-01T00:00:00Z`; the four-digit pad is kept.
        assert_eq!(epoch_ts(-62_135_596_800), "0001-01-01T00:00:00Z");
    }

    /// A reading the kernel would never give (a negative second, a nanosecond field out of [0, 1e9)) is no reading:
    /// it is never turned into a number a grant's end is written from.
    #[test]
    fn a_timespec_out_of_range_is_no_reading() {
        assert_eq!(seconds_of(2, 500_000_000), Ok(2.5));
        for (sec, nsec) in [(-1, 0), (1, 1_000_000_000), (1, -1)] {
            assert!(seconds_of(sec, nsec).is_err(), "({sec}, {nsec}) read as a time");
        }
        assert!(monotonic_s().is_ok_and(|s| s.is_finite() && s >= 0.0));
    }

    /// Each vector read by python3.14 `datetime(y, mo, d, h, mi, s, tzinfo=ZoneInfo(zone)).timestamp()`: the spring gap and
    /// the fall overlap west (Los Angeles), east (Berlin) and south (Sydney) of Greenwich.
    #[test]
    fn wall_to_utc_reads_a_wall_clock_as_python_fold_0() {
        type Wall = (i64, i64, i64, i64, i64, i64);
        let vectors: &[(&str, Wall, i64)] = &[
            ("America/Los_Angeles", (2026, 3, 8, 2, 30, 0), 1772965800),
            ("America/Los_Angeles", (2026, 3, 8, 3, 30, 0), 1772965800),
            ("America/Los_Angeles", (2026, 3, 8, 1, 30, 0), 1772962200),
            ("America/Los_Angeles", (2026, 11, 1, 1, 30, 0), 1793521800),
            ("America/Los_Angeles", (2026, 11, 1, 0, 59, 59), 1793519999),
            ("America/Los_Angeles", (2026, 11, 1, 2, 0, 0), 1793527200),
            ("Europe/Berlin", (2026, 3, 29, 2, 30, 0), 1774747800),
            ("Europe/Berlin", (2026, 3, 29, 3, 0, 0), 1774746000),
            ("Europe/Berlin", (2026, 10, 25, 2, 30, 0), 1792888200),
            ("Europe/Berlin", (2026, 10, 25, 3, 0, 0), 1792893600),
            ("Australia/Sydney", (2026, 10, 4, 2, 30, 0), 1791045000),
            ("Australia/Sydney", (2026, 4, 5, 2, 30, 0), 1775316600),
            ("Asia/Shanghai", (2026, 12, 1, 9, 31, 59), 1796088719),
            ("UTC", (2026, 12, 1, 9, 31, 59), 1796117519),
        ];
        for (zone, (y, mo, d, h, mi, s), want) in vectors {
            let tz = Zone::load(std::path::Path::new("/usr/share/zoneinfo"), zone).unwrap();
            let local = days_from_civil(*y, *mo, *d) * DAY + h * 3600 + mi * 60 + s;
            assert_eq!(tz.wall_to_utc(local), *want, "{zone} {y}-{mo}-{d} {h}:{mi}:{s}");
        }
    }

    /// The written stamp's own reader: gen3 storebackup.py's `datetime.strptime(raw, "%Y-%m-%dT%H:%M:%SZ")` held to the
    /// writer's 20 bytes, which fleetd-store store_backup.rs and fleetd-hooks facts/mood.rs both read.
    #[test]
    fn parse_utc_seconds_reads_only_the_written_form() {
        let at = |s: &str| UtcTimestamp::parse_utc_seconds(s).map(UtcTimestamp::as_unix_f64);
        assert_eq!(at("2026-11-30T00:53:20Z"), Some(1796000000.0));
        assert_eq!(at("2024-02-29T23:59:59Z"), Some(1709251199.0));
        for refused in [
            "2026-02-31T00:00:00Z",
            "2026-11-30T00:53:60Z",
            "2026-11-30T24:00:00Z",
            "2026-11-30t00:53:20z",
            "2026-11-30 00:53:20Z",
            "2026-11-30T00:53:20.5Z",
            "2026-11-30T00:53:20+00:00",
            " 2026-11-30T00:53:20Z",
            "2026-1-30T00:53:20Z",
            "2026-11-30T00:53:2Z",
            "",
        ] {
            assert_eq!(at(refused), None, "{refused:?}");
        }
        let now = UtcTimestamp::from_unix_parts(1796000000, 123).unwrap();
        assert_eq!(UtcTimestamp::parse_utc_seconds(&now.format_utc_seconds()), UtcTimestamp::from_unix_parts(1796000000, 0));
    }

    /// gen3 `pk.strict_ts_epoch` vectors, each read by python3.14 `calendar.timegm(time.strptime(s, "%Y-%m-%dT%H:%M:%SZ"))`
    /// (None: strptime or timegm raised).
    #[test]
    fn strict_ts_epoch_reads_what_strptime_reads() {
        let vectors: &[(&str, Option<f64>)] = &[
        ("2026-11-30T00:53:20Z", Some(1796000000.0)),
        ("2026-11-30t00:53:20z", Some(1796000000.0)),
        ("2026-11-30T0:53:20Z", Some(1796000000.0)),
        ("2026-1-5T1:2:3Z", Some(1767574923.0)),
        ("2026-11- 5T00:00:00Z", Some(1793836800.0)),
        ("2026-11-05T 1:00:00Z", Some(1793840400.0)),
        ("2026-11-05T 0:00:00Z", Some(1793836800.0)),
        ("2026-11- 0T00:00:00Z", None),
        ("2026- 1-05T00:00:00Z", None),
        ("2026-11-05T00: 1:00Z", None),
        ("2026-11-05T00:00: 1Z", None),
        ("2026-11-05T00:00:60Z", Some(1793836860.0)),
        ("2026-11-05T00:00:61Z", Some(1793836861.0)),
        ("2026-11-05T00:00:62Z", None),
        ("2026-11-05T24:00:00Z", None),
        ("2026-11-05T00:60:00Z", None),
        ("2026-00-05T00:00:00Z", None),
        ("2026-13-05T00:00:00Z", None),
        ("2026-02-29T00:00:00Z", None),
        ("2028-02-29T00:00:00Z", Some(1835395200.0)),
        ("2026-02-30T00:00:00Z", None),
        ("2026-11-30T00:53Z", None),
        ("2026-11-30", None),
        (" 2026-11-30T00:53:20Z", None),
        ("2026-11-30T00:53:20Z ", None),
        ("2026-11-30T00:53:20.5Z", None),
        ("2026-11-30T00:53:20+00:00", None),
        ("2026-11-30 00:53:20Z", None),
        ("026-11-30T00:53:20Z", None),
        ("20261-11-30T00:53:20Z", None),
        ("2026-011-30T00:53:20Z", None),
        ("0000-01-01T00:00:00Z", None),
        ("0001-01-01T00:00:00Z", Some(-62135596800.0)),
        ("9999-12-31T23:59:59Z", Some(253402300799.0)),
        ("", None),
        ("Z", None),
        ("2026-11-30T00:53:20", None),
        ("2026-11-30T00:53:2Z", Some(1795999982.0)),
        ("2026-11-30T000:53:20Z", None),
        ("2026-11-30T00:53:20zz", None),
        ];
        for (stamp, want) in vectors {
            assert_eq!(strict_ts_epoch(stamp), *want, "{stamp:?}");
        }
    }

    /// gen3 `pk.parse_ts_epoch` and `calendar.timegm(time.strptime(s, "%Y-%m-%dT%H:%M:%S"))` vectors, each read by
    /// python3.14 over fleet-rebuild's fleetd/pk.py (None: it returned None or strptime raised).
    #[test]
    fn parse_ts_epoch_and_strptime_epoch_read_what_gen3_reads() {
        let vectors: &[(&str, Option<f64>, Option<i64>)] = &[
            ("2026-11-30T00:53:20Z", Some(1796000000.0), None),
            ("2026-11-30T00:53:20", Some(1796000000.0), Some(1796000000)),
            ("2026-11-30T00:53", Some(1795999980.0), None),
            ("2026-11-30", Some(1795996800.0), None),
            ("2026-11-30Z", Some(1795996800.0), None),
            (" 2026-11-30T00:53:20Z ", Some(1796000000.0), None),
            ("2026-11-24T24:00", Some(1795564800.0), None),
            ("2026-11-24T24:00:00Z", Some(1795564800.0), None),
            ("2026-11-24T24:01", None, None),
            ("2026-02-31", None, None),
            ("2026-02-29T00:00:00", None, None),
            ("2024-02-29", Some(1709164800.0), None),
            ("2026-11-30T00:53:60", Some(1796000040.0), Some(1796000040)),
            ("2026-11-30T00:53:61Z", Some(1796000041.0), None),
            ("2026-11-30T00:53:62", None, None),
            ("2026-1-5", Some(1767571200.0), None),
            ("2026-1-5T1:2:3", Some(1767574923.0), Some(1767574923)),
            ("2026-11-30t00:53:20", Some(1796000000.0), Some(1796000000)),
            ("2026-11- 5T00:00:00", Some(1793836800.0), Some(1793836800)),
            ("2026-11-30T 1:00:00", Some(1796000400.0), Some(1796000400)),
            ("2026-11-30T00:53:20.5Z", None, None),
            ("2026-11-30T00:53:20+00:00", None, None),
            ("2026-11-30 00:53:20", None, None),
            ("20261130", None, None),
            ("2026-11-30T00:53:20ZZ", None, None),
            ("2026-11-30T00", None, None),
            ("0000-01-01", None, None),
            ("2026-+1-05", None, None),
            ("2026-11-30T1:2", Some(1796000520.0), None),
            ("2026-11-30T23:59:59z", None, None),
            ("", None, None),
            ("Z", None, None),
        ];
        for (stamp, pk, strptime) in vectors {
            assert_eq!(parse_ts_epoch(stamp), *pk, "parse_ts_epoch {stamp:?}");
            assert_eq!(strptime_epoch(stamp), *strptime, "strptime_epoch {stamp:?}");
        }
        assert_eq!(strptime_head_epoch("2026-11-14T19:58:20.649Z"), Some(1794686300));
        assert_eq!(strptime_head_epoch("2026-1-5T1:2:3"), Some(1767574923));
        assert_eq!(strptime_head_epoch("2026-11-14T19:58:2é"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_thread_cpu_clock_moves_while_running_and_not_while_asleep() {
        let before = thread_cpu().expect("the thread CPU clock reads");
        std::thread::sleep(Duration::from_millis(80));
        let slept = thread_cpu().unwrap() - before;
        assert!(slept < Duration::from_millis(40), "sleeping 80 ms charged {slept:?}");
        let spin_start = thread_cpu().unwrap();
        let began = Instant::now();
        let mut n = 0u64;
        while thread_cpu().unwrap() - spin_start < Duration::from_millis(20)
            && began.elapsed() < Duration::from_secs(2)
        {
            for _ in 0..10_000 {
                n = std::hint::black_box(n.wrapping_add(1));
            }
        }
        let ran = thread_cpu().unwrap() - spin_start;
        assert!(ran >= Duration::from_millis(20), "spinning charged {ran:?}");
    }

    #[test]
    fn a_zones_day_ends_at_its_next_local_midnight() {
        let la = Zone::load(
            std::path::Path::new("/usr/share/zoneinfo"),
            "America/Los_Angeles",
        )
        .unwrap();
        // 2026-12-03 ends at 2026-12-04T00:00 PST = 08:00Z; 2026-07-04 ends at 2026-07-05T00:00 PDT = 07:00Z.
        assert_eq!(la.day_end(2026, 12, 3), Some(1_796_371_200));
        assert_eq!(la.day_end(2026, 7, 4), Some(1_783_234_800));
        assert_eq!(Zone::utc().day_end(2026, 12, 3), Some(1_796_342_400));
        assert_eq!(
            Zone::utc().day_end(9999, 12, 31),
            None,
            "past the UTC range"
        );
        // 2026-12-04T07:59:59Z is still 12-03 in Los Angeles.
        assert_eq!(la.date_at(1_796_371_199), (2026, 12, 3));
        assert_eq!(la.date_at(1_796_371_200), (2026, 12, 4));
        for bad in ["", "..", "a/../b", "/etc/passwd"] {
            assert!(
                Zone::load(std::path::Path::new("/usr/share/zoneinfo"), bad).is_err(),
                "{bad}"
            );
        }
        assert!(Zone::parse(b"TZif1").is_err());
    }

    #[test]
    fn zone_load_accepts_size_limit_and_rejects_one_more_byte() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-infra-tzif-{}",
            crate::crypto::hex_encode(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("UTC");
        #[cfg(unix)]
        let name = {
            std::os::unix::fs::symlink("UTC", dir.join("Local")).unwrap();
            "Local"
        };
        #[cfg(not(unix))]
        let name = "UTC";

        // A fixed UTC type in both TZif bodies, with harmless newline padding.
        let mut bytes = Vec::new();
        for _ in 0..2 {
            bytes.extend_from_slice(b"TZif2");
            bytes.resize(bytes.len() + 15, 0);
            for count in [0u32, 0, 0, 0, 1, 4] {
                bytes.extend_from_slice(&count.to_be_bytes());
            }
            bytes.extend_from_slice(&[0; 6]);
            bytes.extend_from_slice(b"UTC\0");
        }
        bytes.extend_from_slice(b"\nUTC0\n");
        bytes.resize(1 << 20, b'\n');
        std::fs::write(&path, &bytes).unwrap();
        let at_limit = Zone::load(&dir, name);
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).unwrap();
        let over_limit = Zone::load(&dir, name);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(at_limit.unwrap().abbr_at(0), "UTC");
        assert_eq!(over_limit.unwrap_err(), "TZif file exceeds size bound");
    }

    #[test]
    fn a_zone_names_its_designation_at_an_instant() {
        let la = Zone::load(std::path::Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        // 2026-12-03 (standard time) and 2026-07-04 (daylight time), and far past the table where the footer rule answers.
        assert_eq!(la.abbr_at(1_796_371_200), "PST");
        assert_eq!(la.abbr_at(1_783_234_800), "PDT");
        assert_eq!(la.abbr_at(4_102_444_800), "PST");
        assert_eq!(la.abbr_at(4_118_083_200), "PDT");
        assert_eq!(Zone::utc().abbr_at(0), "UTC");
        let r = Rule::parse("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(r.names, ("CET".to_owned(), "CEST".to_owned()));
    }

    #[test]
    fn posix_rules_read() {
        let r = Rule::parse("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(r.std, 3600);
        assert_eq!(r.offset_at(days_from_civil(2026, 7, 1) * DAY), 7200);
        assert_eq!(r.offset_at(days_from_civil(2026, 12, 1) * DAY), 3600);
        assert_eq!(Rule::parse("<+0530>-5:30").unwrap().std, 19800);
    }

    #[test]
    fn calendar_days_parse_strictly() {
        assert_eq!(parse_date("2026-12-03"), Some((2026, 12, 3)));
        for bad in [
            "2026-02-30",
            "2026-13-01",
            "26-12-03",
            "2026-12-03T16:00:00Z",
            "0000-01-01",
            "20261203",
            "",
        ] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
        assert_eq!(
            UtcTimestamp::from_unix_parts(1, 500_000_000)
                .unwrap()
                .as_unix_f64(),
            1.5
        );
    }

    #[test]
    fn gregorian_boundaries_and_round_trip() {
        for (seconds, stamp) in [
            (-62_135_596_800, "0001-01-01T00:00:00Z"),
            (-2_203_891_200, "1900-03-01T00:00:00Z"),
            (-1, "1969-12-31T23:59:59Z"),
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (2_147_483_648, "2038-01-19T03:14:08Z"),
            (253_402_300_799, "9999-12-31T23:59:59Z"),
        ] {
            let ts = UtcTimestamp::from_unix_parts(seconds, 0).unwrap();
            assert_eq!(ts.to_string(), stamp);
            assert_eq!(UtcTimestamp::parse_rfc3339(stamp), Some(ts));
            assert_eq!(ts.format_utc_date(), stamp[..10]);
        }
        for seconds in [
            i64::MIN,
            MIN_UNIX_SECONDS - 1,
            MAX_UNIX_SECONDS + 1,
            i64::MAX,
        ] {
            assert_eq!(UtcTimestamp::from_unix_parts(seconds, 0), None);
        }
        assert_eq!(UtcTimestamp::from_unix_parts(0, NANOS_PER_SECOND), None);
    }

    #[test]
    fn fractions_keep_precision_at_both_ends_of_the_epoch() {
        for (input, parts, canonical) in [
            (
                "1969-12-31T23:59:59.999999999Z",
                (-1, 999_999_999),
                "1969-12-31T23:59:59.999999999Z",
            ),
            (
                "1970-01-01t00:00:00.0100z",
                (0, 10_000_000),
                "1970-01-01T00:00:00.01Z",
            ),
            (
                "9999-12-31T23:59:59.999999999Z",
                (MAX_UNIX_SECONDS, 999_999_999),
                "9999-12-31T23:59:59.999999999Z",
            ),
        ] {
            let ts = UtcTimestamp::parse_rfc3339(input).unwrap();
            assert_eq!(ts.unix_parts(), parts);
            assert_eq!(ts.to_string(), canonical);
            assert_eq!(ts.format_utc_seconds(), format!("{}Z", &canonical[..19]));
        }
    }

    #[test]
    fn offsets_cross_dates_and_cannot_escape_the_utc_range() {
        for (stamp, seconds) in [
            ("1970-01-01T00:29:59+00:30", -1),
            ("1969-12-31T23:29:59-00:31", 59),
            ("1970-01-01T00:00:00-00:00", 0),
            ("1970-01-01T23:59:00+23:59", 0),
            ("0001-01-01T00:01:00+00:01", MIN_UNIX_SECONDS),
            ("9999-12-31T23:58:59-00:01", MAX_UNIX_SECONDS),
        ] {
            assert_eq!(
                UtcTimestamp::parse_rfc3339(stamp).unwrap().unix_parts(),
                (seconds, 0)
            );
        }
        for stamp in ["0001-01-01T00:00:00+00:01", "9999-12-31T23:59:59-00:01"] {
            assert_eq!(UtcTimestamp::parse_rfc3339(stamp), None);
        }
    }

    #[test]
    fn legacy_inputs_are_not_mistaken_for_rfc3339() {
        for stamp in [
            " 1970-01-01 ",
            "1970-01-01Z",
            "19700101",
            "1970-01-01T00:00Z",
            "1970-01-01T00:00:00",
            "1970-01-01 00:00:00z",
            "1970-01-01T05:30+0530",
            "1970-01-01T05:00+05",
            "1970-01-01T00:00:30+00:00:30",
            "1970-01-01T00:00:30+000030",
        ] {
            assert_eq!(
                UtcTimestamp::parse_iso_utc(stamp).map(UtcTimestamp::unix_parts),
                Some((0, 0)),
                "{stamp}"
            );
            assert_eq!(UtcTimestamp::parse_rfc3339(stamp), None, "{stamp}");
        }
    }

    #[test]
    fn legacy_end_of_day_means_next_midnight() {
        for stamp in ["2026-11-24T24:00", "2026-11-24T24:00:00Z"] {
            assert_eq!(
                UtcTimestamp::parse_iso_utc(stamp).map(UtcTimestamp::unix_parts),
                Some((1_795_564_800, 0)),
                "{stamp}"
            );
            assert_eq!(UtcTimestamp::parse_rfc3339(stamp), None);
        }
        for stamp in [
            "2026-11-24T24:01",
            "2026-11-24T24:00:01Z",
            "9999-12-31T24:00",
        ] {
            assert_eq!(UtcTimestamp::parse_iso_utc(stamp), None, "{stamp}");
        }
    }

    #[test]
    fn malformed_fields_do_not_get_normalized() {
        for stamp in [
            "",
            "0000-01-01T00:00:00Z",
            "10000-01-01T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2024-04-31T00:00:00Z",
            "2024-13-01T00:00:00Z",
            "2024-01-00T00:00:00Z",
            "2024-01-01T24:00:00.1Z",
            "2024-01-01T00:60:00Z",
            "2024-01-01T00:00:60Z",
            "2024-01-01T00:00:00+24:00",
            "2024-01-01T00:00:00-00:60",
            "2024-01-01T00:00:00++0:00",
            "2024-01-01T00:00:00+00:00:60",
            "2024-01-01T00:00.1Z",
            "2024-01-01T00:00:00.Z",
            "2024-01-01T00:00:00.1234567890Z",
            "2024-01-01T00:00:00ZZ",
            "2024-01-01T00:00:éZ",
        ] {
            assert_eq!(UtcTimestamp::parse_rfc3339(stamp), None, "{stamp}");
            assert_eq!(UtcTimestamp::parse_iso_utc(stamp), None, "{stamp}");
        }
    }

    #[test]
    fn wall_clock_samples_on_either_side_of_epoch() {
        for (time, parts) in [
            (UNIX_EPOCH - Duration::from_secs(1), (-1, 0)),
            (UNIX_EPOCH - Duration::from_nanos(1), (-1, 999_999_999)),
            (UNIX_EPOCH, (0, 0)),
            (UNIX_EPOCH + Duration::from_nanos(1), (0, 1)),
        ] {
            assert_eq!(
                UtcTimestamp::from_system_time(time).unwrap().unix_parts(),
                parts
            );
        }
    }

    #[test]
    fn deadline_expires_at_equality_with_no_sleep() {
        let start = Instant::now();
        let timeout = Duration::from_millis(20);
        let tick = Duration::from_nanos(1);
        let deadline = Deadline::from_start(start, timeout).unwrap();
        let end = start + timeout;
        assert_eq!(deadline.instant(), end);
        assert_eq!(deadline.remaining_at(start), timeout);
        assert_eq!(deadline.remaining_at(end - tick), tick);
        assert!(!deadline.is_expired_at(end - tick));
        assert!(deadline.is_expired_at(end));
        assert!(deadline.is_expired_at(end + tick));
        assert_eq!(deadline.remaining_at(end), Duration::ZERO);
        assert_eq!(deadline.remaining_at(end + tick), Duration::ZERO);
        assert!(Deadline::from_start(start, Duration::ZERO)
            .unwrap()
            .is_expired_at(start));
        assert_eq!(
            Deadline::from_start(start, Duration::MAX).map(Deadline::instant),
            start.checked_add(Duration::MAX)
        );
    }

    #[test]
    fn extreme_timestamps_do_not_overflow_zone_or_rule_math() {
        let berlin = Rule::parse("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let la = Rule::parse("PST8PDT,M3.2.0,M11.1.0").unwrap();
        let dec = Rule::parse("UTC0UDT-1,M1.1.0,M12.5.0").unwrap();
        for rule in [&berlin, &la, &dec] {
            for t in [i64::MIN, i64::MIN + DAY, i64::MAX - DAY, i64::MAX] {
                let off = rule.offset_at(t);
                assert!(off == rule.std || rule.dst.is_some_and(|(d, _, _)| off == d));
            }
        }
        assert_eq!(berlin.offset_at(i64::MAX), 3600);
        assert_eq!(dec.offset_at(i64::MAX), 3600);
        assert_eq!(dec.offset_at(i64::MIN), 3600);

        let tz_berlin = Zone::load(std::path::Path::new("/usr/share/zoneinfo"), "Europe/Berlin").unwrap();
        let tz_la = Zone::load(std::path::Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        for tz in [&tz_berlin, &tz_la, &Zone::utc()] {
            for t in [i64::MIN, i64::MAX] {
                let _ = tz.offset_at(t);
                let _ = tz.abbr_at(t);
                let (_, m, d) = tz.date_at(t);
                assert!((1..=12).contains(&m) && (1..=31).contains(&d));
                let _ = tz.wall_to_utc(t);
            }
            assert_eq!(tz.day_end(i64::MAX, 1, 1), None);
            assert_eq!(tz.day_end(i64::MIN, 1, 1), None);
        }

        assert_eq!(civil_from_days(i64::MAX), (25_252_734_927_768_524, 7, 27));
        assert_eq!(civil_from_days(i64::MIN), (-25_252_734_927_764_585, 6, 7));
    }

    #[test]
    fn malformed_posix_rules_and_tzif_tables_fail_closed() {
        for bad in [
            "EST999999999999999999",
            "EST-0:0:9223372036854775807EDT,M3.2.0,M11.1.0",
            "EST5EDT,M0.1.0,M11.1.0",
            "EST5EDT,M13.1.0,M11.1.0",
            "EST5EDT,M3.0.0,M11.1.0",
            "EST5EDT,M3.6.0,M11.1.0",
            "EST5EDT,M3.2.7,M11.1.0",
            "EST5EDT,M3.2.-1,M11.1.0",
            "EST5EDT,M3.2.0.1,M11.1.0",
            "EST5EDT,M3.2.0,M11.1.0,extra",
        ] {
            assert!(Rule::parse(bad).is_none(), "expected None for {bad:?}");
        }

        // Minimal TZif v2 header with 1 transition pointing to out-of-range type index 5 while only
        // 1 ttinfo record exists, padded so unchecked reads would read past the ttinfo table.
        let mut oob = Vec::new();
        oob.extend_from_slice(b"TZif2");
        oob.extend_from_slice(&[0u8; 39]);
        oob.extend_from_slice(b"TZif2");
        oob.extend_from_slice(&[0u8; 15]);
        for count in [0u32, 0, 0, 1, 1, 32] {
            oob.extend_from_slice(&count.to_be_bytes());
        }
        oob.extend_from_slice(&0i64.to_be_bytes());
        oob.push(5);
        oob.extend_from_slice(&[0u8; 6]);
        oob.extend_from_slice(&[0u8; 32]);
        assert!(Zone::parse(&oob).is_err(), "out-of-table type index must be rejected");

        // Truncated TZif v2 claiming 100 leap records past EOF.
        let mut trunc = Vec::new();
        trunc.extend_from_slice(b"TZif2");
        trunc.extend_from_slice(&[0u8; 39]);
        trunc.extend_from_slice(b"TZif2");
        trunc.extend_from_slice(&[0u8; 15]);
        for count in [0u32, 0, 100, 0, 0, 0] {
            trunc.extend_from_slice(&count.to_be_bytes());
        }
        assert!(Zone::parse(&trunc).is_err(), "truncated TZif body must be rejected");

        // Crafted 88-byte TZif v2 claiming i32::MAX transitions must fail before allocating.
        let mut oom = Vec::new();
        oom.extend_from_slice(b"TZif2");
        oom.extend_from_slice(&[0u8; 39]);
        oom.extend_from_slice(b"TZif2");
        oom.extend_from_slice(&[0u8; 15]);
        for count in [0u32, 0, 0, i32::MAX as u32, 1, 0] {
            oom.extend_from_slice(&count.to_be_bytes());
        }
        assert!(Zone::parse(&oom).is_err(), "claimed transitions past EOF must fail before allocation");
    }
}
