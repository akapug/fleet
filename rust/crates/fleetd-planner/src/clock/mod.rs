
use fleetd_infra::time::{self, UtcTimestamp, Zone};
use std::path::Path;

/// Now, and the owner's zone. Injected, so a test reads any instant.
#[derive(Clone, Debug)]
pub struct Clock {
    pub now: f64,
    zone: Zone,
    /// Why the named zone did not load, when it did not (UTC stands in).
    pub zone_note: Option<String>,
}

impl Clock {
    pub fn new(now: f64, zoneinfo_dir: &Path, zone: &str) -> Clock {
        match Zone::load(zoneinfo_dir, zone) {
            Ok(z) => Clock {
                now,
                zone: z,
                zone_note: None,
            },
            Err(why) => Clock {
                now,
                zone: Zone::utc(),
                zone_note: Some(format!(
                    "clock.zone {zone:?} did not load ({why}); UTC stands in"
                )),
            },
        }
    }

    pub fn utc(now: f64) -> Clock {
        Clock {
            now,
            zone: Zone::utc(),
            zone_note: None,
        }
    }

    /// The instant the owner-zone day `day` (YYYY-MM-DD) ends: the next local midnight. None for a malformed day.
    pub fn day_end(&self, day: &str) -> Option<f64> {
        let (y, m, d) = time::parse_date(day)?;
        self.zone.day_end(y, m, d).map(|t| t as f64)
    }

    /// An instant as the owner says it: `Sat 11:00 PM PST`.
    pub fn said(&self, t: f64) -> String {
        const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
        let t = t.floor() as i64;
        let (y, m, d) = self.zone.date_at(t);
        let day = DAYS[time::days_from_civil(y, m, d).rem_euclid(7) as usize];
        format!("{day} {} {}", self.zone.clock_12h(t), self.zone.abbr_at(t))
    }

    /// An instant as the owner says it, its day named when it is not today's: `Dec 24, 9:15 PM PDT` (today's own: `9:15 PM PDT`).
    pub fn day_said(&self, t: f64) -> String {
        let t = t.floor() as i64;
        let today = self.zone.date_at(self.now.floor() as i64);
        let clock = self.zone.day_clock(t, today);
        let abbr = self.zone.abbr_at(t);
        if abbr.is_empty() { clock } else { format!("{clock} {abbr}") }
    }

    /// The owner-zone date at `self.now`, as YYYY-MM-DD.
    pub fn today(&self) -> String {
        let (y, m, d) = self.zone.date_at(self.now.floor() as i64);
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// The owner-zone local hour (0..=23) at `self.now`.
    pub fn hour(&self) -> u32 {
        let t = self.now.floor() as i64;
        let local = t + self.zone.offset_at(t);
        (local.rem_euclid(86_400) / 3600) as u32
    }
}

/// `20261216T043000Z`: an instant as a word's clause carries one (ISO 8601's basic form: a clause takes no colon).
pub fn instant(t: f64) -> String {
    utc_stamp(t).replace(['-', ':'], "")
}

/// The instant [`instant`] wrote, or None for any other text.
pub fn parse_instant(s: &str) -> Option<f64> {
    let digits = |r: std::ops::Range<usize>| s.get(r).filter(|d| d.bytes().all(|b| b.is_ascii_digit()));
    let at = format!("{}-{}-{}T{}:{}:{}Z", digits(0..4)?, digits(4..6)?, digits(6..8)?, digits(9..11)?, digits(11..13)?, digits(13..15)?);
    fleetd_infra::time::parse_ts_epoch(&at).filter(|t| instant(*t) == s)
}

/// The UTC date `days` whole days after the instant `t`, as YYYY-MM-DD.
pub fn utc_date_after(t: f64, days: i64) -> String {
    UtcTimestamp::from_unix_parts(t.floor() as i64 + days * 86_400, 0)
        .map_or_else(String::new, UtcTimestamp::format_utc_date)
}

pub fn utc_stamp(t: f64) -> String {
    UtcTimestamp::from_unix_parts(t.floor() as i64, 0)
        .map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}
