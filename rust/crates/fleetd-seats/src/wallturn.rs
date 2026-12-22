//! Two arms owe a seat one continue turn when its dated wall resets, and both type it through the pane waker's guarded
//! continue ([`crate::wake::panewake::continue_pane`]: between or errored turns only, an empty box, a vendor dialog closed
//! first, once per key), never a raw send:

use crate::recipe::{Lookup, Settings};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const LINE_KEY: &str = "seats.wall_continue_line";
pub const RETRY_KEY: &str = "seats.wall_continue_retry_s";
pub const MAX_MISSES_KEY: &str = "seats.wall_continue_max_misses";
pub const SKEW_KEY: &str = "seats.wall_continue_skew_s";
pub const TOLERANCE_KEY: &str = "evenpace.reset_tolerance_s";
pub const LINE_DEFAULT: &str = "[fleet wall-wake] your wall reset at {reset} and nothing ran after it. Please continue the work you were doing, and re-arm your beacon if it is down.";
pub const CONTINUED: [&str; 4] = ["sent", "queued", "already", "running"];
/// The waker's answers no later look can change ([`crate::wake::panewake::continue_pane`]'s unjam): a jammed seat whose screen or box does not read (`blind`: nothing typed) and one still jammed after fleet's one Escape (`stuck`).
pub const FINAL: [&str; 2] = ["blind", "stuck"];
pub const SENDER: &str = "wall-wake";
const TURN_LEAD: &str = "wall-turn/";

#[derive(Debug, Clone, PartialEq)]
pub struct Knobs {
    pub line: String,
    pub retry_s: i64,
    pub max_misses: i64,
    pub skew_s: i64,
    pub tolerance_s: i64,
}

impl Knobs {
    pub fn read(settings: &dyn Settings) -> Knobs {
        let int = |key: &str, fallback: i64| match settings.setting(key) {
            Lookup::Value(Value::Number(n)) => n.as_f64().map_or(fallback, |f| f.trunc() as i64),
            _ => fallback,
        };
        let line = match settings.setting(LINE_KEY) {
            Lookup::Value(Value::String(line)) => line,
            _ => LINE_DEFAULT.to_owned(),
        };
        Knobs { line, retry_s: int(RETRY_KEY, 120), max_misses: int(MAX_MISSES_KEY, 5), skew_s: int(SKEW_KEY, 30), tolerance_s: int(TOLERANCE_KEY, 300) }
    }

    pub fn line_for(&self, reset_at: f64) -> String {
        let at = if reset_at != 0.0 { crate::health::clock_hm(reset_at) } else { "its stated reset".to_owned() };
        self.line.replace("{reset}", &at).split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

pub fn turn_key(seat: &str, reset_at: f64) -> String {
    format!("{TURN_LEAD}{seat}@{}", reset_at.trunc() as i64)
}

pub fn typed_near(rows: &BTreeMap<String, Value>, seat: &str, reset_at: f64, slack: i64) -> Option<String> {
    let lead = format!("{TURN_LEAD}{seat}@");
    rows.keys().find(|key| {
        key.strip_prefix(&lead).and_then(|at| at.trim().parse::<i64>().ok()).is_some_and(|at| (at as f64 - reset_at).abs() <= slack as f64)
    }).cloned()
}

pub trait Waker {
    /// Restore a pane watcher's original banner digest and reset on a door wake after restart.
    fn restore_told(&self, _seat: &str, _told: &str) {}
    /// `(status, detail)` of one guarded continue into `seat` under `key`; `Ok(None)` when it found no record or pane.
    fn resume(&self, seat: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String>;
    fn typed_rows(&self, seat: &str) -> BTreeMap<String, Value>;
}

pub fn type_continue(waker: Option<&dyn Waker>, seat: &str, line: &str, key: &str, reset_at: f64, slack: i64) -> (String, String) {
    let Some(waker) = waker else { return ("unbound".into(), "no pane waker is bound here".into()) };
    if line.is_empty() {
        return ("off".into(), format!("{LINE_KEY} is empty: no turn is typed (the rollback)"));
    }
    if let Some(typed) = typed_near(&waker.typed_rows(seat), seat, reset_at, slack) {
        return ("already".into(), format!("this wall's turn was already typed into its pane ({typed})"));
    }
    match waker.resume(seat, line, key) {
        Ok(Some(got)) => got,
        Ok(None) => ("skipped".into(), "the waker found no record or pane to type into".into()),
        Err(err) => ("skipped".into(), err),
    }
}

/// The lead a missed turn pages and the door it goes through: `deliver(to, text, key)`.
pub struct Pager<'a> {
    pub lead: &'a dyn Fn(&Map<String, Value>) -> Option<String>,
    pub deliver: &'a dyn Fn(&str, &str, &str) -> Result<(), String>,
}

#[allow(clippy::too_many_arguments)]
pub fn page_missed_turn(pager: Option<&Pager<'_>>, record: &Map<String, Value>, seat: &str, reset_at: f64, misses: i64, status: &str, detail: &str, key: &str) -> Option<String> {
    if matches!(status, "off" | "unbound") {
        return None;
    }
    let pager = pager?;
    let lead = (pager.lead)(record)?;
    let detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    let text = format!(
        "[fleet wall-wake] @{seat}'s wall reset at {}, but fleet could not type its continue turn ({misses} look(s); last: {status}: {detail}). It may sit idle: type into its pane or `fleet seat doctor {seat}`.",
        crate::health::clock_hm(reset_at)
    );
    (pager.deliver)(&lead, &text, key).ok().map(|()| lead)
}

/// The missed-turn page `continue_episode` calls: (misses, status, detail, page key, stated reset) -> the lead it paged.
pub type MissPage<'a> = dyn FnMut(i64, &str, &str, &str, f64) -> Option<String> + 'a;

pub fn continue_episode(
    held: &Map<String, Value>, seat: &str, now: f64, knobs: &Knobs,
    look: &mut dyn FnMut(&str, &str, f64) -> (String, String),
    page: &mut MissPage<'_>,
) -> Result<Map<String, Value>, String> {
    let num = |key: &str| held.get(key).and_then(Value::as_f64).filter(|v| *v != 0.0);
    let stated = num("stated_reset_at").or_else(|| num("reset_at")).ok_or("wall park reset_at UNKNOWN")?;
    let key = turn_key(seat, stated);
    let (status, detail) = look(&key, &knobs.line_for(stated), stated);
    let continued = CONTINUED.contains(&status.as_str());
    let misses = held.get("continue_misses").and_then(Value::as_i64).unwrap_or(0) + i64::from(!continued);
    let mut done = held.clone();
    for (k, v) in [("continued", json!(status)), ("continue_why", json!(detail)), ("continue_key", json!(key)), ("continue_misses", json!(misses)), ("stated_reset_at", json!(stated))] {
        done.insert(k.to_owned(), v);
    }
    if !continued && status != "unbound" && !FINAL.contains(&status.as_str()) && misses < knobs.max_misses {
        let at = json!(now + knobs.retry_s as f64);
        let id = crate::lifecycle::episode_id(done.get("binding").unwrap_or(&Value::Null), done.get("process").unwrap_or(&Value::Null), &at)
            .ok_or("a re-armed wall park's episode id cannot be spelled")?;
        for (k, v) in [("phase", json!("parked")), ("hold", json!("watch")), ("reset_at", at), ("id", json!(id))] {
            done.insert(k.to_owned(), v);
        }
        return Ok(done);
    }
    if !continued {
        let paged = page(misses, &status, &detail, &format!("wall-turn-missed:{key}"), stated);
        done.insert("paged_to".to_owned(), json!(paged));
    }
    done.insert("phase".to_owned(), json!("woken"));
    done.insert("ended_at".to_owned(), json!(now));
    Ok(done)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Owed {
    pub key: String,
    pub reset_at: f64,
    pub next_at: f64,
    pub misses: i64,
    pub done: bool,
}

impl Owed {
    /// The turn is due: not yet closed, its next look has come, and its stated reset has passed. A wall's end is never
    /// typed before the instant its wall stated: a gate lifted early by a meter reading leaves the seat's own rest (the
    /// wall door's, read from the same refusal) holding until that instant, so an early look is only held looks and a
    /// page naming a reset that has not come.
    pub fn due(&self, now: f64) -> bool {
        !self.done && now >= self.next_at && now >= self.reset_at
    }
}

pub fn same_wall(told: &str, key: &str, slack: i64) -> bool {
    let (old, new): (Vec<&str>, Vec<&str>) = (told.split('|').collect(), key.split('|').collect());
    if old.len() < 2 || new.len() < 2 || old[0] != new[0] {
        return false;
    }
    matches!((old[1].trim().parse::<i64>(), new[1].trim().parse::<i64>()), (Ok(a), Ok(b)) if slack >= 0 && a.abs_diff(b) <= slack as u64)
}

#[derive(Debug, Clone, Default)]
pub struct Owing {
    pub owed: BTreeMap<String, Owed>,
}

impl Owing {
    pub fn owe(&mut self, seat: &str, key: &str, reset_at: f64, slack: i64, now: f64, knobs: &Knobs) {
        if !reset_at.is_finite() || reset_at <= now {
            return;
        }
        if self.owed.get(seat).is_some_and(|prior| prior.key == key || same_wall(&prior.key, key, slack)) {
            return;
        }
        self.owed.insert(seat.to_owned(), Owed { key: key.to_owned(), reset_at, next_at: reset_at + knobs.skew_s as f64, misses: 0, done: false });
    }

    /// A pending turn a restarted front read back (its stated reset, its next look and its misses so far), restored under
    /// the same key while its retry schedule could still look at it: up to `reset + skew_s + retry_s * max_misses`. Unlike
    /// [`Self::owe`] its reset may have passed, since this is a debt already owed, not a newly stated wall. A terminal
    /// one (`max_misses` reached), one past that bound, or a malformed one is refused. -> restored.
    #[allow(clippy::too_many_arguments)]
    pub fn restore(&mut self, seat: &str, key: &str, reset_at: f64, next_at: f64, misses: i64, now: f64, knobs: &Knobs) -> bool {
        let bound = reset_at + knobs.skew_s as f64 + knobs.retry_s as f64 * knobs.max_misses as f64;
        let sane = reset_at.is_finite() && reset_at > 0.0 && next_at.is_finite() && next_at >= reset_at && now.is_finite();
        if !sane || !(0..knobs.max_misses).contains(&misses) || now > bound {
            return false;
        }
        self.owed.insert(seat.to_owned(), Owed { key: key.to_owned(), reset_at, next_at, misses, done: false });
        true
    }

    pub fn continue_owed(&mut self, seat: &str, record: &Map<String, Value>, now: f64, knobs: &Knobs, waker: Option<&dyn Waker>, pager: Option<&Pager<'_>>) -> Option<(String, String, Option<String>)> {
        let owed = self.owed.get_mut(seat).filter(|o| o.due(now))?;
        let key = turn_key(seat, owed.reset_at);
        let (status, detail) = type_continue(waker, seat, &knobs.line_for(owed.reset_at), &key, owed.reset_at, knobs.tolerance_s);
        if CONTINUED.contains(&status.as_str()) {
            owed.done = true;
            return Some((status, detail, None));
        }
        owed.misses += 1;
        let quiet = matches!(status.as_str(), "unbound" | "off");
        if !quiet && !FINAL.contains(&status.as_str()) && owed.misses < knobs.max_misses {
            owed.next_at = now + knobs.retry_s as f64;
            return Some((status, detail, None));
        }
        owed.done = true;
        let lead = page_missed_turn(pager, record, seat, owed.reset_at, owed.misses, &status, &detail, &format!("wall-turn-missed:{key}"));
        Some((status, detail, lead))
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn same_wall_handles_i64_extremes_without_overflow_panic() {
        let max_key = format!("5h|{}", i64::MAX);
        let min_key = format!("5h|{}", i64::MIN);
        assert!(!same_wall(&max_key, "5h|-1", 60));
        assert!(!same_wall(&min_key, "5h|0", 60));
        assert!(same_wall(&min_key, &min_key, 0));
    }
}
