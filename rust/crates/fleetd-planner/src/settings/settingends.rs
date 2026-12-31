//! A setting that ends by itself: a timed write (`fleet settings set KEY VALUE --until TIME`, the `_settings_until`
//! record the clock lapses) and a word that carries its own end (`antigravity=burn:until=20261223T0330Z` in a word
//! list). The own ends of cap words and lane budgets (told there) and ceilings (written by a rule for one window)
//! are not read here.

use crate::clock::Clock;
use fleetd_infra::settings_until::{parse_until_value, restore_prior, same_value, RECORDS};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Everything of one setting that ends at one instant.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ends {
    /// `fleet` or `fab`: whose settings hold it, and the CLI that renews it.
    pub home: &'static str,
    pub setting: String,
    pub at: f64,
    /// The value that stands until then.
    pub value: Value,
    /// A timed write's fallback: Some(None) is the shipped default, None is no timed write (only words end).
    pub back: Option<Option<Value>>,
    /// The words of the setting that carry this end themselves.
    pub words: Vec<String>,
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect(),
        Value::Object(o) => o.get("add").map(strings).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The end a word's own `until=` or `valid_until=` clause names: an instant, or its owner-zone day's end.
fn word_end(word: &str, clock: &Clock) -> Option<f64> {
    let end = word.split(':').find_map(|c| c.strip_prefix("until=").or_else(|| c.strip_prefix("valid_until=")))?;
    crate::modes::minute_epoch(end).or_else(|| crate::words::ceiling_end(end, clock))
}

/// What in `doc` (one home's settings file) ends after `clock`'s now, or ended less than `past_s` before it, soonest first.
pub(crate) fn ends(home: &'static str, doc: &Map<String, Value>, clock: &Clock, past_s: f64) -> Vec<Ends> {
    let skip = [RECORDS, crate::capacity::CEILING_KEY];
    let from = clock.now - past_s;
    let records = doc.get(RECORDS).and_then(Value::as_object);
    let mut out = Vec::new();
    for (setting, value) in doc.iter().filter(|(k, _)| !skip.contains(&k.as_str())) {
        let mut by: BTreeMap<String, Ends> = BTreeMap::new();
        let mut at = |at: f64, back: Option<Option<Value>>, word: Option<String>| {
            let e = by.entry(crate::clock::instant(at)).or_insert_with(|| Ends {
                home, setting: setting.clone(), at, value: value.clone(), back: None, words: Vec::new() });
            if back.is_some() {
                e.back = back;
            }
            e.words.extend(word);
        };
        // A record whose value is not the one standing was written over: the clock leaves that setting alone.
        if let Some(rec) = records.and_then(|r| r.get(setting)).and_then(Value::as_object).filter(|r| r.get("value").is_some_and(|v| same_value(v, value))) {
            if let Some(end) = rec.get("until").and_then(parse_until_value).filter(|t| *t > from) {
                at(end, Some(restore_prior(rec)), None);
            }
        }
        let cap = [crate::capacity::WORDS_KEY, crate::capacity::LANES_KEY].contains(&setting.as_str());
        for word in strings(value).into_iter().filter(|_| !cap) {
            if let Some(end) = word_end(&word, clock).filter(|t| *t > from) {
                at(end, None, Some(word));
            }
        }
        out.extend(by.into_values());
    }
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out
}

/// The first 240 characters, and a mark when that cut it.
pub(crate) fn brief(s: &str) -> String {
    let cut: String = s.chars().take(240).collect();
    if cut.len() < s.len() { format!("{cut}…") } else { cut }
}

fn shown(v: &Value) -> String {
    brief(&v.as_str().map_or_else(|| v.to_string(), str::to_owned))
}

/// What a ledger row's change did, for a reader: a list's words that came and went, any other value before and after.
pub(crate) fn change(before: &Value, after: &Value) -> String {
    let (old, new) = (strings(before), strings(after));
    let but = |a: &[String], b: &[String]| brief(&a.iter().filter(|w| !b.contains(w)).cloned().collect::<Vec<_>>().join(", "));
    let whole = |v: &Value| if v.is_null() { "its shipped default".to_owned() } else { shown(v) };
    match (before.is_array() || before.is_null(), after.is_array(), but(&new, &old), but(&old, &new)) {
        (true, true, added, dropped) if !added.is_empty() || !dropped.is_empty() => {
            [("added", added), ("took out", dropped)].iter().filter(|(_, w)| !w.is_empty()).map(|(said, w)| format!("{said} {w}")).collect::<Vec<_>>().join("; ")
        }
        _ => format!("{} -> {}", whole(before), whole(after)),
    }
}

impl Ends {
    /// The state file's prefix for this end, and the once-key it carries.
    pub(crate) fn standing(&self) -> String {
        format!("timed:{}:{}:{}:", self.home, self.setting, crate::clock::instant(self.at))
    }

    pub(crate) fn key(&self, now: f64) -> String {
        format!("{}{}", self.standing(), if self.at <= now { "expired" } else { "pre" })
    }

    /// A word list as it reads after the end; None where only the shipped default is left.
    pub(crate) fn after(&self) -> Option<Vec<String>> {
        match &self.back {
            None => Some(strings(&self.value).into_iter().filter(|w| !self.words.contains(w)).collect()),
            Some(back) => back.as_ref().map(strings),
        }
    }

    /// The words that stop counting and the ones that come back, for a list; the whole values otherwise.
    pub(crate) fn moved(&self) -> (Vec<String>, Vec<String>) {
        let now = strings(&self.value);
        let Some(back) = &self.back else { return (self.words.clone(), Vec::new()) };
        let then = back.as_ref().map(strings).unwrap_or_default();
        (now.iter().filter(|w| !then.contains(w)).cloned().collect(), then.iter().filter(|w| !now.contains(w)).cloned().collect())
    }

    /// The register names the change names: a word of what goes or comes back that is exactly a seat.
    pub(crate) fn names(&self, seat: impl Fn(&str) -> bool) -> Vec<String> {
        let (gone, back) = self.moved();
        let mut out: Vec<String> = Vec::new();
        for name in gone.iter().chain(&back).flat_map(|w| w.split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))) {
            if seat(name) && !out.iter().any(|o| o == name) {
                out.push(name.to_owned());
            }
        }
        out
    }

    /// `default` is the shipped value, `more` what the end does beyond the setting itself.
    pub(crate) fn text(&self, now: f64, default: Option<&Value>, more: &str) -> String {
        let (gone, back) = self.moved();
        let what = match &self.back {
            None => format!("its word {} counts no longer", brief(&gone.join(", "))),
            Some(None) => format!("{} falls back to its shipped default{}", shown(&self.value), default.map_or_else(String::new, |d| format!(" {}", shown(d)))),
            Some(Some(then)) if self.value.is_array() && then.is_array() => {
                let part = |said: &str, w: &[String]| (!w.is_empty()).then(|| format!("{said} {}", brief(&w.join(", "))));
                let parts: Vec<String> = [part("drops", &gone), part("gets back", &back)].into_iter().flatten().collect();
                if parts.is_empty() { "it falls back to the same words in another order".into() } else { format!("it falls back to the list before: {}", parts.join("; ")) }
            }
            Some(Some(then)) => format!("{} falls back to {}", shown(&self.value), shown(then)),
        };
        let ended = self.at <= now;
        let (verb, then, keep) = if ended { ("ended", "now", "set it again") } else { ("ends", "then", "keep it") };
        let with = match (&self.back, self.words.first().and_then(|w| w.split_once(":until="))) {
            (None, Some((head, _))) => format!("--add '{head}:until=YYYYMMDDTHHMMZ' --because TEXT"),
            _ => "VALUE --because TEXT [--until TIME]".to_owned(),
        };
        format!("[settings] {} ({}) {verb} by itself at {}; {then} {what}.{more} To {keep}, `{} settings set {} {with}`.",
                self.setting, self.home, crate::clock::utc_stamp(self.at), self.home, self.setting)
    }

    /// Whether `row` of the settings ledger put `word` on the list, or, with no word, wrote the value that ends here.
    pub(crate) fn written_by(&self, row: &Value, word: Option<&String>) -> bool {
        let (before, after) = (&row["change"][0], &row["change"][1]);
        word.map_or_else(|| same_value(after, &self.value), |w| strings(after).contains(w) && !strings(before).contains(w))
    }
}
