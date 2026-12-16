//! `wallturn` — A WALL'S END IS THE SEAT'S TURN (gen3 task/13161; owner 12-05: a walled seat "sits on an api error"
//! until a person types).
//!
//! Two arms owe a seat one continue turn when its dated wall resets, and both type it through the pane waker's guarded
//! continue ([`crate::wake::panewake::continue_pane`]: between or errored turns only, an empty box, a vendor dialog closed
//! first, once per key), never a raw send:
//!
//! - **the wall park's wake** over a live seat (gen3 `fleetd/seats/wallpark.py` `Lifecycle._continue`): a `watch` park
//!   (gen3 parks one over a seat not proven between turns when its freeze refuses) whose absolute deadline passed.
//!   A miss re-arms the SAME episode `seats.wall_continue_retry_s` later as a watch, and the
//!   `seats.wall_continue_max_misses`th miss pages the seat's lead once and closes it ([`continue_episode`]);
//! - **a stated vendor quota wall** (gen3 `fleetd/seats/wallhold.py` `DevinAutoContinue._owe`/`_continue_owed`): the
//!   reset its pane dated owes the turn `seats.wall_continue_skew_s` after it ([`Owing`]).
//!
//! Both type under ONE key per seat and stated reset ([`turn_key`], gen3 96e07a8f05c1, Grok's read cd9b42ba395c: two
//! keys typed one seat twice) and read the waker's typed-row ledger for any turn within `evenpace.reset_tolerance_s` of
//! that reset ([`typed_near`]), so the second arm's look is `already` and closes with no line and no page. An unbound
//! waker or the rollback's empty line closes a turn with NO page (gen3 ff5011df1535: `page_missed_turn` skips `off` and
//! `unbound`). Every threshold is a setting, read through [`Knobs`] with gen3's shipped default when it does not read.
//!
//! NOT HERE, and why: the freeze/stop holding act, the thaw and the relaunch wake (gen3 `Lifecycle.park`/`_hold`/`wake`
//! over `freezeverb`, `resume.plan` and `_launch`) need the host freezer and the launch boundary duty 2 does not drive
//! yet; a freeze- or stop-held park is left for them, and only a `watch` park over a live seat wakes here.

use crate::recipe::{Lookup, Settings};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// gen3 `seats.wall_continue_line`: the turn a wall's end types; `{reset}` is the stated reset's clock. Empty is the rollback.
pub const LINE_KEY: &str = "seats.wall_continue_line";
/// gen3 `seats.wall_continue_retry_s`: seconds between looks after a miss.
pub const RETRY_KEY: &str = "seats.wall_continue_retry_s";
/// gen3 `seats.wall_continue_max_misses`: looks before the lead is paged once.
pub const MAX_MISSES_KEY: &str = "seats.wall_continue_max_misses";
/// gen3 `seats.wall_continue_skew_s`: seconds past a stated vendor reset before its turn is typed.
pub const SKEW_KEY: &str = "seats.wall_continue_skew_s";
/// gen3 `evenpace.reset_tolerance_s`: two resets this close are one wall.
pub const TOLERANCE_KEY: &str = "evenpace.reset_tolerance_s";
/// gen3 `wallpark.continue_line`'s fallback when the line does not read (the shipped default).
pub const LINE_DEFAULT: &str = "[fleet wall-wake] your wall reset at {reset} and nothing ran after it. Please continue the work you were doing, and re-arm your beacon if it is down.";
/// gen3 `wallpark.CONTINUED`: the waker's answers that END a wall's continue (the line went, was already typed for this
/// key, or the seat is in a turn already, which is the turn the wall's end owed).
pub const CONTINUED: [&str; 4] = ["sent", "queued", "already", "running"];
/// The waker's answers no later look can change ([`crate::wake::panewake::continue_pane`]'s unjam): a jammed seat whose
/// screen or box does not read (`blind`: nothing typed) and one still jammed after fleet's one Escape (`stuck`). The arm
/// stops looking at once and pages the lead once. gen3 escalates a stuck one to a stop and a resume of its saved session
/// (fleetd/seats/wallpark.py `escalate_stuck`); gen5 has no launch boundary in duty 2, so it pages only (owed).
pub const FINAL: [&str; 2] = ["blind", "stuck"];
/// gen3 `wallpark.WALL_SENDER`: the machine sender a missed turn's page is written from.
pub const SENDER: &str = "wall-wake";
/// gen3 `wallpark.TURN_KEY`'s lead: `wall-turn/<seat>@<int stated reset>`.
const TURN_LEAD: &str = "wall-turn/";

/// The wall-turn thresholds, each gen3's shipped default when its setting does not read (gen3 `_setting_int`: a value
/// that is not an int or float, a bool included, is the default; a float is truncated).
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

    /// gen3 `continue_line`: the line with `{reset}` as the stated reset's `HH:MMZ`, its whitespace collapsed. '' is off.
    pub fn line_for(&self, reset_at: f64) -> String {
        let at = if reset_at != 0.0 { crate::health::clock_hm(reset_at) } else { "its stated reset".to_owned() };
        self.line.replace("{reset}", &at).split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// gen3 `turn_key`: the ONE typed-row key for a seat's turn at one stated reset, shared by both arms.
pub fn turn_key(seat: &str, reset_at: f64) -> String {
    format!("{TURN_LEAD}{seat}@{}", reset_at.trunc() as i64)
}

/// gen3 `_typed_near`: the key of a turn already typed into `seat` for a stated reset within `slack` seconds of
/// `reset_at`, else None. Two readers of one wall land seconds apart, so the same reset is a window, not an epoch.
pub fn typed_near(rows: &BTreeMap<String, Value>, seat: &str, reset_at: f64, slack: i64) -> Option<String> {
    let lead = format!("{TURN_LEAD}{seat}@");
    rows.keys().find(|key| {
        key.strip_prefix(&lead).and_then(|at| at.trim().parse::<i64>().ok()).is_some_and(|at| (at as f64 - reset_at).abs() <= slack as f64)
    }).cloned()
}

/// The pane waker a wall's continue types through (gen3 `panewake.resume` and its typed-row ledger).
pub trait Waker {
    /// `(status, detail)` of one guarded continue into `seat` under `key`; `Ok(None)` when it found no record or pane.
    fn resume(&self, seat: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String>;
    /// The seat's typed-row ledger (gen3 `_typed_rows`: an unreadable ledger is empty).
    fn typed_rows(&self, seat: &str) -> BTreeMap<String, Value>;
}

/// gen3 `type_continue`: one look. `unbound` when no waker is bound here, `off` for the rollback's empty line, `already`
/// when a turn for this stated reset is on the ledger; every other word is the waker's own.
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

/// gen3 `page_missed_turn`: tell the seat's lead once that its wall ended and fleet could not type its turn -> the lead
/// told, else None. `off` and `unbound` page nobody (ff5011df1535): a look again could not help, and nothing failed.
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

/// gen3 `Lifecycle._continue`: the episode a wall park's wake leaves after one look. `look(key, line, stated)` types; a
/// look in [`CONTINUED`] closes it `woken`; a miss short of `max_misses` re-arms it `parked` as a `watch` `retry_s`
/// ahead (its id re-hashed over the new deadline, the STATED reset kept for the key, the line and the page); the last
/// miss, or an unbound waker, pages through `page` (which skips `off`/`unbound`) and closes it `woken`.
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

/// One stated wall's owed turn (gen3 `DevinAutoContinue.owed[seat]`).
#[derive(Debug, Clone, PartialEq)]
pub struct Owed {
    pub key: String,
    pub reset_at: f64,
    pub next_at: f64,
    pub misses: i64,
    pub done: bool,
}

/// gen3 `_same_wall`: two told keys (`<window>|<reset epoch>[|<digest>]`) name one wall: same window, resets within `slack`.
pub fn same_wall(told: &str, key: &str, slack: i64) -> bool {
    let (old, new): (Vec<&str>, Vec<&str>) = (told.split('|').collect(), key.split('|').collect());
    if old.len() < 2 || new.len() < 2 || old[0] != new[0] {
        return false;
    }
    matches!((old[1].trim().parse::<i64>(), new[1].trim().parse::<i64>()), (Ok(a), Ok(b)) if slack >= 0 && a.abs_diff(b) <= slack as u64)
}

/// The turns stated walls owe, by seat (gen3 `DevinAutoContinue.owed`).
#[derive(Debug, Clone, Default)]
pub struct Owing {
    pub owed: BTreeMap<String, Owed>,
}

impl Owing {
    /// gen3 `_owe`: a stated wall owes its seat one turn at its reset + `skew_s`. The same wall restated (a key within
    /// `slack`) keeps the one it owes; a reset already behind is no new debt.
    pub fn owe(&mut self, seat: &str, key: &str, reset_at: f64, slack: i64, now: f64, knobs: &Knobs) {
        if !reset_at.is_finite() || reset_at <= now {
            return;
        }
        if self.owed.get(seat).is_some_and(|prior| prior.key == key || same_wall(&prior.key, key, slack)) {
            return;
        }
        self.owed.insert(seat.to_owned(), Owed { key: key.to_owned(), reset_at, next_at: reset_at + knobs.skew_s as f64, misses: 0, done: false });
    }

    /// gen3 `_continue_owed`: at a stated wall's reset, one look through the waker under the shared [`turn_key`]. A miss
    /// looks again `retry_s` later; the `max_misses`th pages the lead once. -> `(status, detail)` of the look, or None
    /// when nothing is owed or due.
    pub fn continue_owed(&mut self, seat: &str, record: &Map<String, Value>, now: f64, knobs: &Knobs, waker: Option<&dyn Waker>, pager: Option<&Pager<'_>>) -> Option<(String, String, Option<String>)> {
        let owed = self.owed.get_mut(seat).filter(|o| !o.done && now >= o.next_at)?;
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
