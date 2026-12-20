//! Meter offboarding: a meter the owner cancelled, or a pane-host account no seat ever drew, leaves every capacity
//! surface instead of reading UNKNOWN for ever. One reader of two settings, shared by the board, the modes, the
//! planner's pools, `fleet creds` and the seat facts card:
//!
//! - `capacity.offboarded_meters` (words `meter=why`): a pool, or a seat's family, whose name, family or provider
//!   carries the meter word as whole dash-separated tokens is offboarded, named once with its why.
//! - `capacity.hide_unused_accounts` (bool): a pane-host pool whose family no seat record in the register has ever
//!   drawn is an account seen, not a fleet pool.
//!
//! Render and judgement only: no seat is retired and no record is deleted here.

use crate::capacity::Seat;
use crate::modes::family_word;
use crate::pools::Pool;
use crate::settings::Settings;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// One offboard record: the meter word and the why the setting carries.
#[derive(Clone, Debug, PartialEq)]
pub struct Off {
    pub meter: String,
    pub why: String,
}

/// A pool the offboard record removed, with the record that removed it.
#[derive(Clone, Debug, PartialEq)]
pub struct Dropped {
    pub pool: String,
    pub meter: String,
    pub why: String,
}

impl Dropped {
    pub fn to_json(&self) -> Value {
        json!({"pool": self.pool, "meter": self.meter, "why": self.why})
    }
}

/// The `capacity.offboarded_meters` records, in setting order. A word with no `=why` still offboards, its why said so.
pub fn entries(s: &Settings) -> Vec<Off> {
    s.words("capacity.offboarded_meters").iter().filter_map(|w| {
        let (meter, why) = w.split_once('=').map_or((w.as_str(), ""), |(m, y)| (m, y));
        let meter = meter.trim().to_lowercase();
        (!meter.is_empty()).then(|| Off { meter, why: if why.trim().is_empty() { "no reason recorded".to_owned() } else { why.trim().to_owned() } })
    }).collect()
}

fn tokens(word: &str) -> Vec<String> {
    word.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_lowercase).collect()
}

/// The record whose meter word is a run of whole tokens of any of `names` (so "morph" is the pool
/// "x-morph-ultra-y" and the family "morph-ultra-k31", never a pool that merely contains the letters).
pub fn hit<'a>(offs: &'a [Off], names: &[&str]) -> Option<&'a Off> {
    let named: Vec<Vec<String>> = names.iter().map(|n| tokens(n)).collect();
    offs.iter().find(|o| {
        let want = tokens(&o.meter);
        !want.is_empty() && named.iter().any(|have| have.windows(want.len()).any(|w| w == want.as_slice()))
    })
}

/// The pools that stay, and the ones the records removed.
pub fn drop_pools(pools: Vec<Pool>, s: &Settings) -> (Vec<Pool>, Vec<Dropped>) {
    let offs = entries(s);
    if offs.is_empty() {
        return (pools, Vec::new());
    }
    let (mut keep, mut gone) = (Vec::new(), Vec::new());
    for p in pools {
        match hit(&offs, &[&p.name, &p.family, p.provider.as_deref().unwrap_or_default()]) {
            Some(o) => gone.push(Dropped { pool: p.name.clone(), meter: o.meter.clone(), why: o.why.clone() }),
            None => keep.push(p),
        }
    }
    (keep, gone)
}

/// The same drop over pool rows as the pane-host reader states them.
pub fn drop_rooms(rooms: Vec<Value>, s: &Settings) -> (Vec<Value>, Vec<Dropped>) {
    let offs = entries(s);
    if offs.is_empty() {
        return (rooms, Vec::new());
    }
    let (mut keep, mut gone) = (Vec::new(), Vec::new());
    for r in rooms {
        let text = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
        match hit(&offs, &[&text("name"), &text("family"), &text("provider")]) {
            Some(o) => gone.push(Dropped { pool: text("name"), meter: o.meter.clone(), why: o.why.clone() }),
            None => keep.push(r),
        }
    }
    (keep, gone)
}

/// A pane-host pool row no seat ever drew is an account seen, not a fleet pool (`capacity.hide_unused_accounts`).
/// Drawn means a register seat of any state names its family (or its record's provider), or the row names a drawing seat.
/// A register that did not read, holds no seat, or holds a seat whose record or family did not read proves nothing about
/// who draws: every row stays. A row the vendor or stated layer also
/// states by name stays, those being fleet's own readings. Returns the rows that stay and the names set aside.
pub fn drop_unused(rooms: Vec<Value>, register: Option<&BTreeMap<String, Seat>>, stated_names: &[String], s: &Settings) -> (Vec<Value>, Vec<String>) {
    let on = s.flag("capacity.hide_unused_accounts");
    let Some(register) = register.filter(|r| on && !r.is_empty() && r.values().all(|seat| seat.record.is_some() && seat.family.is_ok())) else { return (rooms, Vec::new()) };
    let mut drawn: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for seat in register.values() {
        drawn.insert(seat.name.to_lowercase());
        if let Ok(f) = &seat.family {
            drawn.insert(family_word(f, s).to_lowercase());
        }
        if let Some(p) = seat.record.as_ref().and_then(|r| r["provider"].as_str()).filter(|p| !p.is_empty()) {
            drawn.insert(family_word(p, s).to_lowercase());
        }
    }
    let (mut keep, mut aside) = (Vec::new(), Vec::new());
    for r in rooms {
        let text = |k: &str| r[k].as_str().map(|t| family_word(t, s).to_lowercase()).filter(|t| !t.is_empty());
        let name = r["name"].as_str().unwrap_or_default().to_owned();
        let seen = [text("family"), text("provider")].into_iter().flatten().any(|f| drawn.contains(&f))
            || r["drawn_by"].as_array().is_some_and(|d| !d.is_empty())
            || stated_names.contains(&name);
        if seen {
            keep.push(r);
        } else {
            aside.push(set_aside_label(&r));
        }
    }
    aside.sort();
    aside.dedup();
    (keep, aside)
}

/// The name an account set aside by `drop_unused` is reported under: its family, else its pool name.
fn set_aside_label(row: &Value) -> String {
    row["family"].as_str().filter(|f| !f.is_empty()).or_else(|| row["name"].as_str()).unwrap_or_default().to_owned()
}

/// The rows that stay once the accounts a Room already set aside are removed (the same judgement, not a second read of it).
pub fn without_set_aside(rooms: Vec<Value>, aside: &[String]) -> Vec<Value> {
    rooms.into_iter().filter(|r| !aside.contains(&set_aside_label(r))).collect()
}

/// The board's and creds' one folded line for the offboarded meters, none when nothing was dropped.
pub fn offboarded_line(dropped: &[Dropped]) -> Option<String> {
    let mut seen: Vec<String> = Vec::new();
    for d in dropped {
        let said = format!("{} ({})", d.meter, d.why);
        if !seen.contains(&said) {
            seen.push(said);
        }
    }
    (!seen.is_empty()).then(|| format!("  offboarded: {}", seen.join("; ")))
}

/// The one line for the accounts the pane host lists that no seat draws, none when there are none.
pub fn unused_line(names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| format!("  accounts seen, not fleet pools: {}", names.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meter_word_matches_whole_tokens_only() {
        let offs = vec![Off { meter: "morph".into(), why: "cancelled".into() }];
        assert!(hit(&offs, &["fleet-x-morph-ultra-ds41f pool"]).is_some());
        assert!(hit(&offs, &["morph-ultra-k31"]).is_some());
        assert!(hit(&offs, &["amorphous pool"]).is_none());
        assert!(hit(&offs, &["claude max pool"]).is_none());
    }
}
