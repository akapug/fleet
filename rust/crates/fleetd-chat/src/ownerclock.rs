
use crate::settings::Settings;
use fleetd_infra::time::{ago_words, parse_ts_epoch, Zone};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// `clock.zone`'s shipped default (fleetd-store shipped_fleet.json), read when no override names another.
const DEFAULT_ZONE: &str = "America/Los_Angeles";
const ZONEINFO: &str = "/usr/share/zoneinfo";

pub const STAMP_MOST: usize = 48;

/// The zone last loaded and its name: one `clock.zone` stands per process, so a read costs no file.
static ZONE: Mutex<Option<(String, Arc<Zone>)>> = Mutex::new(None);

fn zone_of(settings: &Settings) -> Arc<Zone> {
    let named = settings.lookup("clock.zone").and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty());
    let name = named.unwrap_or_else(|| DEFAULT_ZONE.to_owned());
    let mut held = ZONE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, zone)) = held.as_ref().filter(|(n, _)| *n == name) {
        return zone.clone();
    }
    let zone = Arc::new(Zone::load(Path::new(ZONEINFO), &name).unwrap_or_else(|_| Zone::utc()));
    *held = Some((name, zone.clone()));
    zone
}

/// The owner's clock at one instant: every row of one read is measured from the same `now`.
pub struct OwnerClock {
    zone: Arc<Zone>,
    now: i64,
}

impl OwnerClock {
    pub fn of(settings: &Settings) -> Self {
        Self::at(zone_of(settings), crate::readop::now_epoch())
    }

    pub fn at(zone: Arc<Zone>, now: i64) -> Self {
        Self { zone, now }
    }

    /// `PT` for PST and PDT alike, as he says it; any other zone's own designation.
    fn word(&self, t: i64) -> String {
        let abbr = self.zone.abbr_at(t);
        match abbr.as_str() {
            "PST" | "PDT" | "MST" | "MDT" | "CST" | "CDT" | "EST" | "EDT" => format!("{}T", &abbr[..1]),
            _ => abbr,
        }
    }

    pub fn day(&self, t: i64) -> String {
        let (year, month, day) = self.zone.date_at(t);
        format!("{year:04}-{month:02}-{day:02}")
    }

    pub fn clock(&self, ts: &str) -> Option<String> {
        let t = parse_ts_epoch(ts)?.floor() as i64;
        Some(format!("{} {}", self.zone.clock_12h(t), self.word(t)))
    }

    /// The clock, with its date when that is not today, and no age.
    pub fn when(&self, ts: &str) -> Option<String> {
        let t = parse_ts_epoch(ts)?.floor() as i64;
        Some(self.when_epoch(t))
    }

    /// [`Self::when`] for a Unix second.
    pub fn when_epoch(&self, t: i64) -> String {
        format!("{} {}", self.zone.day_clock(t, self.zone.date_at(self.now)), self.word(t))
    }

    pub fn stamp(&self, ts: &str) -> Option<String> {
        let t = parse_ts_epoch(ts)?.floor() as i64;
        Some(format!("{}, {} ago", self.when(ts)?, ago_words(self.now.saturating_sub(t))))
    }

    /// The words before a delivered line's `@<UTC stamp>`, with a space after them, or "" when `ts` is no time. A delivered
    /// line is kept and compared, so these depend on the row alone: no age, and the date only when his is not the stamp's.
    pub fn beside(&self, ts: &str) -> String {
        let Some(t) = parse_ts_epoch(ts).map(|t| t.floor() as i64) else { return String::new() };
        format!("{} {} ", self.zone.day_clock(t, Zone::utc().date_at(t)), self.word(t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(now: &str) -> OwnerClock {
        let zone = Zone::load(Path::new(ZONEINFO), DEFAULT_ZONE).expect("zoneinfo");
        OwnerClock::at(Arc::new(zone), parse_ts_epoch(now).unwrap() as i64)
    }

    // danger: reached-people: a front told the owner a row of 3:05 AM was written at 10:05 AM
    #[test]
    fn a_row_reads_on_the_owners_clock_over_midnight_and_over_the_clock_change() {
        let cases = [
            // The row the front told him wrong.
            ("2026-12-23T18:44:00Z", "2026-12-23T11:05:00Z", "3:05 AM PT, 7h ago"),
            ("2026-12-23T08:10:00Z", "2026-12-23T07:59:00Z", "Dec 22, 11:59 PM PT, 11m ago"),
            ("2026-12-23T08:10:00Z", "2026-12-23T08:00:00Z", "12:00 AM PT, 10m ago"),
            ("2026-12-24T01:00:00Z", "2026-12-23T23:00:00Z", "3:00 PM PT, 2h ago"),
            ("2027-01-01T18:00:00Z", "2026-12-31T20:00:00Z", "Dec 31 2026, 12:00 PM PT, 22h ago"),
            ("2026-11-01T12:00:00Z", "2026-11-01T08:30:00Z", "1:30 AM PT, 3h ago"),
            ("2026-11-01T12:00:00Z", "2026-11-01T09:30:00Z", "1:30 AM PT, 2h ago"),
            ("2026-11-01T12:00:00Z", "2026-11-01T06:59:00Z", "Oct 31, 11:59 PM PT, 5h ago"),
            ("2026-03-08T12:00:00Z", "2026-03-08T09:59:00Z", "1:59 AM PT, 2h ago"),
            ("2026-03-08T12:00:00Z", "2026-03-08T10:00:00Z", "3:00 AM PT, 2h ago"),
        ];
        for (now, ts, want) in cases {
            let got = at(now).stamp(ts).unwrap();
            assert_eq!(got, want, "{ts} read at {now}");
            assert!(got.len() <= STAMP_MOST);
        }
        assert_eq!(at("2026-12-23T18:44:00Z").stamp("no time"), None);
        let clock = at("2026-12-25T18:44:00Z");
        assert_eq!(clock.beside("2026-12-23T11:05:00Z"), "3:05 AM PT ", "the stamp beside it holds the date");
        assert_eq!(clock.beside("2026-12-23T04:05:00Z"), "Dec 22, 8:05 PM PT ", "his day is not the stamp's");
    }
}
