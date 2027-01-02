
use crate::owneraway::{self, Flag};
use crate::store::ChatStore;
use fleetd_infra::time::Zone;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A computer that left counts as a leaving only after this long: a closed lid that opens again at once is no leaving.
const LEFT_FOR_S: i64 = 300;
/// So long without a word or a computer of his coming back, and he counts as gone.
const SILENT_FOR_S: i64 = 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Where { Computer, Phone, Gone, Unknown }

impl Where {
    pub fn word(self) -> &'static str {
        match self {
            Self::Computer => "computer",
            Self::Phone => "phone",
            Self::Gone => "gone",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub place: Where,
    /// The second it has been so since, where one is known.
    pub since: Option<i64>,
    pub why: String,
    /// He said it himself; else it is a guess.
    pub said: bool,
}

/// His newest word: its second, whether it was spoken in a phone call, and the device its console row names.
struct Word {
    at: i64,
    called: bool,
    device: Option<String>,
}

/// Each computer he writes from: whether it is there, and the second of that change.
type Computers = BTreeMap<String, (bool, Option<i64>)>;

fn unknown(why: impl Into<String>) -> Reading { Reading { place: Where::Unknown, since: None, why: why.into(), said: false } }

/// The computer that left last, and when; None while one of them is there or none is on record.
fn all_left(computers: &Computers) -> Option<(&str, i64)> {
    if computers.values().any(|c| c.0) { return None; }
    computers.iter().filter_map(|(name, c)| Some((name.as_str(), c.1?))).max_by_key(|c| c.1)
}

/// The rules, the first that holds.
fn decides(flag: &Flag, guess: bool, word: Result<Option<Word>, String>, computers: Result<Computers, String>, zone: &Zone, now: i64) -> Reading {
    let clock = |at: i64| zone.day_clock(at, zone.date_at(now));
    match flag {
        Flag::Away { since, .. } => {
            let since = since.map(|s| s as i64);
            let why = since.map_or_else(|| "you said so".to_owned(), |at| format!("you said so at {}", clock(at)));
            return Reading { place: Where::Gone, since, why, said: true };
        }
        Flag::Unknown(why) => return unknown(why.clone()),
        Flag::Present => {}
    }
    if !guess { return unknown("the guess is switched off"); }
    let (word, computers) = match (word, computers) {
        (Ok(Some(word)), Ok(computers)) => (word, computers),
        (Ok(None), _) => return unknown("no word of yours on record"),
        (Err(why), _) | (_, Err(why)) => return unknown(why),
    };
    let read = |place, since, why| Reading { place, since: Some(since), why, said: false };
    // A computer of his that came back is a sign of him, as a word is: somebody opened it.
    let back = computers.iter().filter(|(_, c)| c.0).filter_map(|(name, c)| Some((name.as_str(), c.1?))).max_by_key(|c| c.1).filter(|c| c.1 > word.at);
    let silent = now - back.map_or(word.at, |c| c.1) >= SILENT_FOR_S;
    let quiet = || read(Where::Gone, word.at, format!("no word since {}", clock(word.at)));
    if let Some((name, left)) = all_left(&computers) {
        if word.at > left {
            return if silent { quiet() } else { read(Where::Phone, word.at, format!("wrote at {} while {name} was off the network", clock(word.at))) };
        }
        if now - left >= LEFT_FOR_S {
            return read(Where::Gone, left, format!("{name} left the network at {}, last word at {}", clock(left), clock(word.at)));
        }
        // During the grace period use his last word as usual. Leaving is not a return that can free a his:computer row.
    }
    if silent { return quiet(); }
    if let Some((name, at)) = back { return read(Where::Computer, at, format!("{name} came back on the network at {}", clock(at))); }
    // A device that is none of the computers on record is a phone; with none on record nobody can tell.
    let phone = word.called || word.device.is_some_and(|d| !computers.is_empty() && !computers.contains_key(&d.to_ascii_lowercase()));
    let from = if phone { ", from your phone" } else { "" };
    read(if phone { Where::Phone } else { Where::Computer }, word.at, format!("last word at {}{from}", clock(word.at)))
}

/// How many rows from the record's end his newest word is looked for in: an older word read late stands behind newer ones.
const NEWEST_IN: usize = 500;

/// His newest word at the end of the record: one proven his, or one heard from him in a phone call. The record is the one
/// every reader holds parsed, so a page drawn again reads no byte of it.
fn newest(store: &ChatStore) -> Result<Option<Word>, String> {
    let settings = store.settings();
    let owners = crate::needs_act::owner_names(&settings);
    let prompts = crate::ackop_cache::owner_prompts(&crate::ackop::owner_record_path(store, &settings))?;
    let words = (prompts.len().saturating_sub(NEWEST_IN)..prompts.len()).filter_map(|n| {
        let prompt = prompts.at(n);
        let r = &prompt.row;
        if !(r.is_his(&owners) || r.phoned) { return None; }
        Some(Word { at: prompt.at?, called: r.phoned, device: r.console.as_ref().and(r.device.clone()) })
    });
    Ok(words.max_by_key(|w| w.at))
}

fn computers(store: &ChatStore) -> Result<Computers, String> { crate::hiscomputers::last(&store.fleet_global().join(crate::hiscomputers::RECORD_REL)) }

fn guess(store: &ChatStore) -> bool { store.settings().flag("away.guess") }

/// Where he is at second `now`.
pub fn read(store: &ChatStore, now: i64) -> Reading {
    let settings = store.settings();
    let zone: Arc<Zone> = fleetd_infra::stepins::owner_zone(settings.foreign("clock.zone").as_ref().and_then(Value::as_str)).1.into();
    decides(&owneraway::read(&store.chat_dir), guess(store), newest(store), computers(store), &zone, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: a wrong "gone" leaves a person's row waiting while he is here.
    #[test]
    fn where_he_is_by_the_first_rule_that_holds() {
        const NOW: i64 = 1_798_810_800;
        let away = Flag::Away { by: None, via: None, since: Some((NOW - 60) as f64) };
        let word = |ago: i64, device: &str| Ok(Some(Word { at: NOW - ago, called: false, device: (!device.is_empty()).then(|| device.to_owned()) }));
        let laptop = |there: bool, ago: i64| Ok(Computers::from([("sams-laptop".to_owned(), (there, Some(NOW - ago)))]));
        let at = |flag: &Flag, guess, word, computers| decides(flag, guess, word, computers, &Zone::utc(), NOW).place;
        let here = Flag::Present;
        use Where::{Computer, Gone, Phone, Unknown};
        assert_eq!([
            at(&away, false, word(0, ""), laptop(true, 0)),
            at(&here, false, word(0, ""), laptop(true, 0)),
            at(&here, true, Ok(None), laptop(false, 600)),
            at(&here, true, word(60, ""), laptop(false, 600)),
            at(&here, true, word(3700, ""), laptop(false, 7200)),
            at(&here, true, word(900, ""), laptop(false, 600)),
            at(&here, true, word(900, ""), laptop(false, 100)),
            at(&here, true, word(3600, ""), laptop(true, 7200)),
            at(&here, true, word(9000, ""), laptop(true, 600)),
            at(&here, true, word(60, "sams-phone"), laptop(true, 600)),
            at(&here, true, word(60, "Sams-Laptop"), laptop(true, 600)),
            at(&here, true, word(60, ""), Ok(Computers::new())),
            at(&here, true, Err("unreadable".into()), laptop(false, 600)),
            at(&here, true, word(9000, ""), Err("unreadable".into())),
            at(&Flag::Unknown("unreadable".into()), true, word(0, ""), laptop(true, 0)),
        ], [Gone, Unknown, Unknown, Phone, Gone, Gone, Computer, Gone, Computer, Phone, Computer, Computer, Unknown, Unknown, Unknown]);
    }
}
