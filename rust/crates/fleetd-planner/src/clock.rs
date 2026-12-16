//! The owner's clock: now, and where an owner-zone calendar day ends (a cap word's `valid_until=YYYY-MM-DD` stands through
//! that whole day in the owner's zone, gen3 fleetd/capwordvalues.py `word_day`). The zone and the calendar are
//! fleetd_infra::time's (DECISIONS.md: time and time zones come only from there); this is the planner's reading of them.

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
    /// `zone` read from `<dir>/<zone>`; one that does not load is UTC with a note, as gen3's `owner_zone` reads it.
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

    /// The owner-zone date at `self.now`, as YYYY-MM-DD.
    pub fn today(&self) -> String {
        let (y, m, d) = self.zone.date_at(self.now.floor() as i64);
        format!("{y:04}-{m:02}-{d:02}")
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

/// `2026-12-03T09:56:20Z`: the ledger's stamp (gen3 rows carry this form).
pub fn utc_stamp(t: f64) -> String {
    UtcTimestamp::from_unix_parts(t.floor() as i64, 0)
        .map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn la(now: f64) -> Clock {
        Clock::new(now, Path::new("/usr/share/zoneinfo"), "America/Los_Angeles")
    }

    #[test]
    fn a_day_ends_at_the_owner_zones_next_midnight() {
        let c = la(0.0);
        assert!(c.zone_note.is_none(), "{:?}", c.zone_note);
        assert_eq!(c.day_end("2026-12-03"), Some(1796371200.0));
        assert_eq!(c.day_end("2026-07-04"), Some(1783234800.0));
        assert_eq!(Clock::utc(0.0).day_end("2026-12-03"), Some(1796342400.0));
    }

    #[test]
    fn today_is_the_owner_zones_date() {
        assert_eq!(la(1796371199.0).today(), "2026-12-03");
        assert_eq!(la(1796371200.0).today(), "2026-12-04");
    }

    #[test]
    fn malformed_days_and_zones_say_so() {
        let c = Clock::utc(0.0);
        for bad in [
            "2026-02-30",
            "2026-13-01",
            "26-12-03",
            "2026-12-03T16:00:00Z",
            "9999-12-31",
            "",
        ] {
            assert_eq!(c.day_end(bad), None, "{bad}");
        }
        let c = Clock::new(0.0, Path::new("/usr/share/zoneinfo"), "Not/AZone");
        assert!(c.zone_note.unwrap().contains("UTC stands in"));
        assert_eq!(utc_stamp(1796342400.0), "2026-12-04T00:00:00Z");
        assert_eq!(utc_date_after(1796342399.0, 1), "2026-12-04");
    }
}
