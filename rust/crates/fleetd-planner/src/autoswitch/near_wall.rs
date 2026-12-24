//! No measured pace, or a reading past orcaread.max_age_s: autoswitch.wall_pace_default_min stands in, and the line says so.
//! A whole-percent setting (99, 100) computes nothing. A refusal still answers whatever this missed. The timer passes every
//! five minutes, so from autoswitch.wall_look_pct on Kicker::watch_wall looks every autoswitch.wall_look_every_s.

use super::{email_of, rule, Pass};
use crate::orcaread;
use serde_json::{json, Value};

/// The state key of the reading the use is computed from: `{account, percent, read_at, seen_at, tried}`.
const KEY: &str = "near_wall";
/// A whole percent is the nearest one: 99 is read from 98.5 on.
const ROUNDING: f64 = 0.5;

/// What one look at an account read.
#[derive(Default)]
pub struct Near {
    /// It is at or past autoswitch.wall_look_pct: look again soon.
    pub close: bool,
    /// The computed use reached the setting (the wall itself speaks for a reading at or past it).
    pub fire: Option<String>,
    /// A pass has reason to run now and none has tried since this percent was first read.
    pub due: bool,
    pub said: Option<String>,
}

/// When an account whose reading `percent` was first read at `read_at`, observed by the host at `seen_at`, is left for a wall of
/// `bar` at `pace_s` seconds a percent.
pub fn due_at(bar: f64, percent: f64, read_at: f64, seen_at: f64, pace_s: f64, margin_s: f64) -> f64 {
    let reached = read_at + (bar - percent).max(0.0) * pace_s;
    reached.min(seen_at + (100.0 - percent + ROUNDING) * pace_s - margin_s)
}

impl Pass<'_> {
    /// The computed use of `account` against a weekly wall of `bar`. Records when each percent was first read.
    pub fn near_wall(&mut self, account: &str, bar: f64) -> Near {
        let entry = self.usage_entry(account).unwrap_or_default();
        let limit = self.num("orcaread.max_age_s");
        let mut held = self.usage(account).1;
        // The reader takes an observation up to usageread.interval_s after the host made it, so a reading past its age
        // limit is first looked for in the host's own record.
        if held.is_none_or(|h| self.now - h.2 > limit) {
            held = held.into_iter().chain(self.host_reading(account)).max_by(|a, b| a.2.total_cmp(&b.2));
        }
        let Some((percent, reset, seen)) = held else { return Near::default() };
        if percent < self.num("autoswitch.wall_look_pct") || reset.is_some_and(|r| r <= self.now) {
            if !self.get(KEY).is_null() { self.set(KEY, Value::Null); }
            return Near::default();
        }
        let mut held = self.get(KEY).clone();
        if held["account"] != account || held["percent"].as_f64() != Some(percent) {
            held = json!({"account": account, "percent": percent, "read_at": self.now, "seen_at": seen});
            self.set(KEY, held.clone());
        }
        let untried = held["tried"].is_null();
        let stale = self.now - seen > limit;
        let near = Near { close: true, ..Near::default() };
        if percent >= bar && !stale {
            return Near { due: untried, ..near };
        }
        if bar.fract() == 0.0 || percent < bar.floor() && !stale {
            return near;
        }
        let measured = self.recent_pace(&entry).filter(|_| !stale);
        let (pace_s, basis) = match measured {
            Some((window, per_h)) => (3600.0 / per_h, format!("{:.1} min a percent over the last {window}", 60.0 / per_h)),
            None => {
                let min = self.num("autoswitch.wall_pace_default_min");
                (min * 60.0, format!("{} min a percent, the default (autoswitch.wall_pace_default_min): {}", rule::g(min), if stale {
                    format!("the reading is {:.0} min old, past orcaread.max_age_s {}", (self.now - seen) / 60.0, rule::g(limit))
                } else {
                    "no pace was measured".into()
                }))
            }
        };
        let read = held["read_at"].as_f64().unwrap_or(self.now);
        let due = due_at(bar, percent, read, held["seen_at"].as_f64().unwrap_or(seen), pace_s, self.num("autoswitch.wall_margin_s"));
        let from = format!("weekly_all {}% first read {}, {basis}", rule::g(percent), &crate::clock::utc_stamp(read)[11..]);
        if reset.is_some_and(|r| r <= due.max(self.now)) {
            return Near { said: Some(format!("near its weekly wall ({from}), but its week resets first: used to its end")), ..near };
        }
        if self.now < due {
            return Near { said: Some(format!("near its weekly wall ({from}): left at {}", &crate::clock::utc_stamp(due)[11..])), ..near };
        }
        Near { fire: Some(format!("weekly wall: computed use reached {}% ({from})", rule::g(bar))), due: untried, ..near }
    }

    /// The pane host's newest weekly reading of the account (orcaread.rs), when it reads.
    fn host_reading(&self, account: &str) -> Option<super::HeldReading> {
        let key = rule::measured_key(account);
        let rows = orcaread::account_readings(orcaread::load(&self.root, &self.s).as_ref(), &self.s, self.now);
        let row = orcaread::reading_of(&rows, "claude", &key)?;
        let week = row["windows"].as_array()?.iter().find(|w| w["label"] == "7d")?;
        Some((week["used_pct"].as_f64()?, week["reset_at"].as_f64(), row["observed_at"].as_f64()?))
    }

    /// The usage reader's pace of the weekly window over the last hours (its word, percent an hour): the longest it measured
    /// inside capacity.pace.recent_window_s (usageread.pace_windows names which it measures). None when none reads, or only a floor.
    fn recent_pace(&self, entry: &Value) -> Option<(String, f64)> {
        let recent = self.num("capacity.pace.recent_window_s");
        entry["pace"]["7d"].as_array()?.iter().filter(|p| p["why"].is_null() && p["floor"] != true)
            .filter_map(|p| Some((p["seconds"].as_f64().filter(|s| *s <= recent)?, p["window"].as_str()?, p["pct_per_h"].as_f64().filter(|r| r.is_finite() && *r > 0.0)?)))
            .max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, word, per_h)| (word.to_owned(), per_h))
    }

    /// A pass acted on this reading: no look starts another pass on the same percent (the timer's own passes go on trying).
    pub(super) fn near_wall_tried(&mut self) {
        let mut held = self.get(KEY).clone();
        if held.is_object() {
            held["tried"] = json!(self.now);
            self.set(KEY, held);
        }
    }

    /// One look between two passes at the account the fleet home burns.
    pub(super) fn look_at_wall(&mut self) -> Near {
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        match self.alias_target().and_then(|home| email_of(&home, max)) {
            Some(account) => self.near_wall(&account, self.rule.week_wall),
            None => Near::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::due_at;

    /// Every weekly refusal the log and the native history both hold: minutes a percent over the two hours before the first
    /// 99 was observed, and minutes from that observation to the refusal. The bound falls before each, even read ten
    /// minutes late, and never in the first pace.
    #[test]
    fn the_bound_falls_before_every_recorded_refusal() {
        for (pace, refused) in [(15.3, 36.8), (27.7, 165.6), (17.0, 29.8), (9.6, 17.4), (23.9, 40.5), (22.9, 47.1), (23.0, 55.9), (23.7, 39.4)] {
            for late in [0.0, 5.0, 10.0] {
                let due = due_at(99.5, 99.0, late * 60.0, 0.0, pace * 60.0, 60.0) / 60.0;
                assert!(due < refused, "{pace} min a percent, read {late} min late: left at {due}, refused at {refused}");
                assert!(due >= pace * 0.5, "{due}");
            }
        }
    }
}
