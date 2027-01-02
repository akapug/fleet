//! Reads the process-cached shipped catalogs (`Catalog::cached_fleet` / `Catalog::cached_fab`, zero re-parse per look)
//! and checks every falsy default against its record and live setting override (via `SettingsDuty::fold`).

use fleetd_infra::time::{civil_from_days, days_from_civil, parse_date, UtcTimestamp};

use super::catalog::Catalog;
use super::val::{self, Value};
use super::SettingsDuty;

const OFF_CHOICES: [&str; 5] = ["off", "none", "disabled", "never", "no"];
const CLASSES: [&str; 6] = ["deliberate", "site", "owner", "superseded", "forgotten", "trial"];
const FIELDS: [&str; 5] = ["off_because", "off_class", "flip_row", "until", "on_test"];
const VALUE_FIELD: &str = "not_a_switch";
const OWED: &str = "OWED";
const OWED_BY: &str = "2026-11-18";
const SWEEP_BY: &str = "2026-12-03";

const UNTIL_GRANDFATHERED: &[(&str, &str)] = &[
    ("alive.statusline", "2026-12-15"),
    ("away.ending_mode", "2026-12-15"),
    ("calibrate.apply", "2026-12-15"),
    ("disk.auto_apply", "2026-12-15"),
    ("door.rules", "2026-12-15"),
    ("experts.claude_bg_host", "2026-12-15"),
    ("fabd_node.witness_core", "2026-12-15"),
    ("gcloop.worktree_auto_apply", "2026-12-15"),
    ("incidents.effects_enabled", "2026-12-15"),
    ("incidents.enabled", "2026-12-15"),
    ("inject.enabled", "2026-12-15"),
    ("launch.workspace_enabled", "2026-12-15"),
    ("notary.seats", "2026-12-15"),
    ("project:land.create_target", "2026-12-15"),
    ("seats.front_pilots", "2026-12-31"),
    ("service:admit.allow_overcommit", "2026-12-15"),
    ("service:fab.learn_clamp_lists", "2026-12-15"),
    ("service:node.autosleep_enabled", "2026-12-15"),
    ("service:queue.supersede_running", "2026-12-15"),
    ("trash.reap_apply", "2026-12-15"),
];

/// One overdue or unrecorded default-off switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CensusRow {
    pub product: String,
    pub key: String,
    pub why: String,
    pub flip_row: String,
    pub due: String,
}

/// What starts the readiness clock. Never export a live setting value to the pager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadySince {
    Landing,
    Receipt(String),
    Unknown(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffSwitch {
    pub product: String,
    pub key: String,
    pub flip_row: String,
    pub word: Option<String>,
    pub since: ReadySince,
}

/// The setting that says a box builds fleet: the checkout its releases are built from. No other fact says it as safely:
/// the shipped `land.next.projects` names fleet on every box, and rows leave a task ledger. This one cannot go quiet
/// alone: a box that loses it gets no new release either.
const BUILDS_FLEET: &str = "release.follow.repo";

/// Whether the dates of the switches bind this box. They are the promises of those who build fleet, kept in their own
/// task rows (`flip_row`); who installed it can settle none of them. A fact that did not read judges: an alarm that
/// rests on a missing answer must not go quiet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judged {
    BuildsFleet,
    Unread(String),
    NotHere,
}

impl std::fmt::Display for Judged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Judged::BuildsFleet => f.write_str("judged: this box builds fleet"),
            Judged::Unread(why) => write!(f, "judged: whether this box builds fleet did not read, {why}"),
            Judged::NotHere => write!(f, "not judged here: this box does not build fleet, {BUILDS_FLEET} names no checkout"),
        }
    }
}

impl CensusReading {
    /// The reading of a box the dates do not bind, a plain fact; None where they are judged. The stack's item and the
    /// console's Rainbow Compact both ask here.
    pub fn plain(&self) -> Option<String> {
        (self.judged == Judged::NotHere)
            .then(|| format!("{} switches ship off, {} still off here ({})", self.switches, self.off, self.judged))
    }
}

/// One default-off census reading across the inspected catalogs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CensusReading {
    pub switches: u64,
    /// The switches whose live value is not on (one that did not read counts: nothing says it is on).
    pub off: u64,
    /// Whose dates these are. Not this box's: `overdue` is empty and [`CensusReading::plain`] is the whole reading.
    pub judged: Judged,
    /// Independent of calendar overdue: the goal clock starts on landing or a passing receipt.
    pub readiness: Vec<OffSwitch>,
    /// Only an observed on value can discharge a page; absence from readiness is not evidence.
    pub live: Vec<(String, String, Option<String>)>,
    pub overdue: Vec<CensusRow>,
    pub asks: Vec<OffAsk>,
    pub source: String,
    pub tree: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffAsk {
    pub product: String,
    pub key: String,
    pub flip_row: String,
    pub since: i64,
    pub owner_press: bool,
    pub kind: String,
}

pub const OFF_ASK_S: f64 = 6.0 * 3600.0;

/// Judge which off keys stand past [`OFF_ASK_S`]: a key the front has seen off for six hours or more is asked about.
/// Pure: the readings in, the rows out, nothing read or written.
pub fn judge_off_asks(mut rows: Vec<OffAsk>, now_s: f64) -> Vec<OffAsk> {
    rows.retain(|row| (now_s - row.since as f64) >= OFF_ASK_S);
    rows
}

pub fn owner_press(entry: &Value) -> bool {
    if entry.get("off_class").and_then(Value::as_str) == Some("owner") {
        return true;
    }
    let Some(because) = entry.get("off_because").and_then(Value::as_str) else { return false };
    let because = because.to_ascii_lowercase();
    const WORDS: [&str; 9] = [
        "owner's word", "owner word", "his word", "his typed word", "owner's typed word", "owner's press", "his press",
        "owner's own hand", "his own hand",
    ];
    WORDS.iter().any(|w| because.contains(w))
}

fn grandfathered_until(key: &str) -> Option<&'static str> {
    UNTIL_GRANDFATHERED
        .iter()
        .find_map(|&(k, u)| (k == key).then_some(u))
}

/// True when a catalog entry's shipped default reads off: null, false, 0 (int/number), empty text or words, or an off choice.
pub fn is_falsy(entry: &Value) -> bool {
    let kind = entry.get("type").and_then(Value::as_str);
    let Some(value) = entry.get("default") else {
        return true;
    };
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Str(s) if s.is_empty() => true,
        Value::Array(items) if items.is_empty() => true,
        Value::Int(s) if matches!(kind, Some("int" | "number")) => s.parse::<i128>().ok() == Some(0),
        Value::Float(f) if matches!(kind, Some("int" | "number")) => *f == 0.0,
        Value::Str(s) if kind == Some("choice") => {
            OFF_CHOICES.contains(&s.trim().to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

fn is_val_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Int(s) => s.parse::<i128>().ok() == Some(0),
        Value::Float(f) => *f == 0.0,
        Value::Str(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// True when a live value still reads as the shipped off: equal to it, or falsy as it is.
pub fn still_off(current: &Value, default: &Value) -> bool {
    current == default || (is_val_falsy(current) && is_val_falsy(default))
}

fn valid_flip_row(s: &str) -> bool {
    let Some((proj, num)) = s.split_once('/') else {
        return false;
    };
    let proj_ok = (1..=64).contains(&proj.len())
        && proj.as_bytes()[0].is_ascii_alphanumeric()
        && proj
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let num_ok = (1..=9).contains(&num.len())
        && (b'1'..=b'9').contains(&num.as_bytes()[0])
        && num.bytes().all(|b| b.is_ascii_digit());
    proj_ok && num_ok
}

fn valid_day(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }
    let Some((y, m, d)) = parse_date(s) else {
        return false;
    };
    civil_from_days(days_from_civil(y, m, d)) == (y, m, d)
}

fn valid_on_when(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("receipt:") else {
        return false;
    };
    match rest.split_once('#') {
        Some((glob, ev)) => {
            !glob.is_empty()
                && !glob.chars().any(char::is_whitespace)
                && !ev.is_empty()
                && ev
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        }
        None => !rest.is_empty() && !rest.chars().any(char::is_whitespace),
    }
}

fn is_not_a_switch(entry: &Value) -> bool {
    entry
        .get(VALUE_FIELD)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// True when an `off_class: "site"` entry holds a value only a host can know (not a bool/choice switch):
/// such a setting is never "turned on" in shipped defaults, so it carries no `until` and never counts as overdue.
fn site_host_value(entry: &Value) -> bool {
    let off_class = entry.get("off_class").and_then(Value::as_str).unwrap_or("");
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    off_class == "site" && !matches!(kind, "bool" | "choice" | "")
}

pub fn record_error(key: &str, entry: &Value) -> Option<String> {
    if !matches!(entry, Value::Object(_)) {
        return Some(format!("{key} has no record"));
    }
    if let Some(v) = entry.get(VALUE_FIELD) {
        if !matches!(v, Value::Null) {
            return if v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                None
            } else {
                Some(format!("{key}: {VALUE_FIELD} must say, in words, why the falsy default is a value"))
            };
        }
    }
    let site_no_until = site_host_value(entry);
    let has_until = entry.get("until").is_some_and(|v| !matches!(v, Value::Null));
    let missing: Vec<&str> = FIELDS
        .iter()
        .copied()
        .filter(|&f| {
            if f == "until" && site_no_until && !has_until {
                return false;
            }
            !entry.get(f).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
        })
        .collect();
    if !missing.is_empty() {
        return Some(format!("{key} ships off and its record lacks {}", missing.join(", ")));
    }
    let off_class = entry.get("off_class").and_then(Value::as_str).unwrap_or("");
    if !CLASSES.contains(&off_class) {
        return Some(format!("{key}: off_class {off_class:?} is not one of {}", CLASSES.join(", ")));
    }
    let flip_row = entry.get("flip_row").and_then(Value::as_str).unwrap_or("");
    if !valid_flip_row(flip_row) {
        return Some(format!("{key}: flip_row {flip_row:?} is not a row (<project>/N)"));
    }
    let until = entry.get("until").and_then(Value::as_str).unwrap_or("");
    if (!site_no_until || has_until) && !valid_day(until) {
        return Some(format!("{key}: until {until:?} is not a calendar day (YYYY-MM-DD)"));
    }
    if let Some(when) = entry.get("on_when").filter(|v| !matches!(v, Value::Null)) {
        if !when.as_str().is_some_and(valid_on_when) {
            return Some(format!("{key}: on_when is not a switch-on check (receipt:<glob>[#<event>])"));
        }
    }
    if let Some(by_word) = entry.get("on_when_by_word").filter(|v| !matches!(v, Value::Null)) {
        let ok = val::as_map(by_word).is_some_and(|pairs| {
            !pairs.is_empty()
                && pairs
                    .iter()
                    .all(|(w, spec)| !w.trim().is_empty() && spec.as_str().is_some_and(valid_on_when))
        });
        if !ok {
            return Some(format!(
                "{key}: on_when_by_word must map each word to a switch-on check (receipt:<glob>[#<event>])"
            ));
        }
    }
    let on_test = entry.get("on_test").and_then(Value::as_str).unwrap_or("");
    if on_test == OWED && (until.is_empty() || until > OWED_BY) {
        return Some(format!("{key} owes its ON test past {OWED_BY}"));
    }
    None
}

fn utc_today(now_s: f64) -> Result<String, String> {
    if !now_s.is_finite() || now_s <= 0.0 {
        return Err("invalid clock timestamp for default-off census".into());
    }
    UtcTimestamp::from_unix_parts(now_s.floor() as i64, 0)
        .map(UtcTimestamp::format_utc_date)
        .ok_or_else(|| "clock timestamp out of UTC date range".into())
}

/// Evaluate the default-off census over explicit `(product, catalog)` slices with a live value lookup.
pub fn evaluate_catalogs(
    catalogs: &[(&str, &Catalog)],
    live: &dyn Fn(&str, &str) -> Option<Value>,
    now_s: f64,
    source: &str,
    tree: &str,
) -> Result<CensusReading, String> {
    let today = utc_today(now_s)?;
    let mut switches = 0u64;
    let mut still = 0u64;
    let mut overdue = Vec::new();
    let mut readiness = Vec::new();
    let mut enabled = Vec::new();
    let mut asks = Vec::new();
    for &(product, cat) in catalogs {
        for (key, entry) in &cat.keys {
            if !is_falsy(entry) {
                continue;
            }
            if is_not_a_switch(entry) {
                continue;
            }
            switches += 1;
            let default = entry.get("default").unwrap_or(&Value::Null);
            let current = live(product, key);
            let off = current.as_ref().map(|v| still_off(v, default));
            still += u64::from(off != Some(false));
            if record_error(key, entry).is_some() {
                readiness.push(OffSwitch {
                    product: product.into(), key: key.clone(), word: None, flip_row: String::new(),
                    since: ReadySince::Unknown("missing or invalid switch record"),
                });
                overdue.push(CensusRow {
                    product: product.to_owned(),
                    key: key.clone(),
                    why: "no record".into(),
                    flip_row: entry
                        .get("flip_row")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    due: "no-record".into(),
                });
                continue;
            }
            let until = entry.get("until").and_then(Value::as_str).unwrap_or("");
            let off_class = entry.get("off_class").and_then(Value::as_str).unwrap_or("");
            let flip_row = entry.get("flip_row").and_then(Value::as_str).unwrap_or("");
            let swept = grandfathered_until(key) == Some(until) && SWEEP_BY < until;
            let due = if swept { SWEEP_BY } else { until };
            let mut record = |word: Option<String>, since| readiness.push(OffSwitch {
                product: product.to_owned(), key: key.clone(), flip_row: flip_row.to_owned(), word, since,
            });
            if let Some(Value::Object(by_word)) = entry.get("on_when_by_word") {
                match &current {
                    Some(Value::Array(words)) if words.iter().all(|w| w.as_str().is_some()) => {
                        for (word, spec) in by_word {
                            if words.iter().any(|w| w.as_str() == Some(word.as_str())) {
                                enabled.push((product.to_owned(), key.clone(), Some(word.clone())));
                            } else if let Some(spec) = spec.as_str() {
                                record(Some(word.clone()), ReadySince::Receipt(spec.to_owned()));
                            }
                        }
                    }
                    Some(_) => {
                        record(None, ReadySince::Unknown("live words unreadable"));
                        continue;
                    }
                    None => {} // reported once below
                }
            }
            if off == Some(false) {
                enabled.push((product.to_owned(), key.clone(), None));
                continue;
            }
            if off.is_none() {
                record(None, ReadySince::Unknown("live value unreadable"));
            } else if let Some(spec) = entry.get("on_when").and_then(Value::as_str) {
                record(None, ReadySince::Receipt(spec.to_owned()));
            } else if !matches!(off_class, "owner" | "site" | "superseded") {
                record(None, ReadySince::Landing);
            }
            if off == Some(true) && off_class == "deliberate" && valid_flip_row(flip_row) {
                asks.push(OffAsk {
                    product: product.to_owned(),
                    key: key.clone(),
                    flip_row: flip_row.to_owned(),
                    since: now_s as i64,
                    owner_press: owner_press(entry),
                    kind: entry.get("type").and_then(Value::as_str).unwrap_or("").to_owned(),
                });
            }
            if site_host_value(entry) && until.is_empty() {
                continue;
            }
            if due >= today.as_str() {
                continue;
            }
            let tail = if swept {
                format!(", grandfathered until {until}")
            } else {
                String::new()
            };
            overdue.push(CensusRow {
                product: product.to_owned(),
                key: key.clone(),
                why: format!("{off_class} since {due} ({flip_row}){tail}"),
                flip_row: flip_row.to_owned(),
                due: due.to_owned(),
            });
        }
    }
    Ok(CensusReading {
        switches,
        off: still,
        judged: Judged::BuildsFleet,
        readiness,
        live: enabled,
        overdue,
        asks,
        source: source.to_owned(),
        tree: tree.to_owned(),
    })
}

/// Evaluate the default-off census over the shipped `fleet` and `fab` catalogs against `duty`'s live fold, its dates
/// judged only where they bind ([`Judged`]).
pub fn evaluate_shipped(duty: &SettingsDuty, now_s: f64) -> Result<CensusReading, String> {
    let fleet_cat = Catalog::cached_fleet();
    let fab_cat = Catalog::cached_fab();
    let fold = duty.fold();
    let fleet = fold.get("fleet").map(|p| (p, p.preload_layers(None)));
    let fab = fold.get("fab").map(|p| (p, p.preload_layers(None)));
    let live = |product: &str, key: &str| {
        let pair = match product {
            "fleet" => fleet.as_ref(),
            "fab" => fab.as_ref(),
            _ => None,
        };
        pair.and_then(|(p, layers)| p.lookup_with_layers(key, None, Some(layers), now_s))
            .map(|(v, _)| v)
    };
    let mut reading = evaluate_catalogs(
        &[("fleet", fleet_cat.as_ref()), ("fab", fab_cat.as_ref())],
        &live,
        now_s,
        "shipped_fleet.json + shipped_fab.json",
        "this binary's shipped catalogs",
    )?;
    let repo = fleet.as_ref().map(|(p, layers)| p.text_or_why(BUILDS_FLEET, layers, now_s));
    reading.judged = match repo {
        Some(Ok(repo)) if repo.is_empty() => Judged::NotHere,
        Some(Ok(_)) => Judged::BuildsFleet,
        Some(Err(why)) => Judged::Unread(why),
        None => Judged::Unread("no fleet settings here".to_owned()),
    };
    if reading.judged == Judged::NotHere {
        reading.overdue.clear();
    }
    Ok(reading)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_from(raw: &str) -> Catalog {
        Catalog::from_json_str(raw).expect("valid synthetic catalog")
    }

    #[test]
    fn overdue_detects_missing_records_past_until_grandfathered_and_respects_live_on() {
        let cat = catalog_from(
            r#"{
                "keys": {
                    "a.value_only": {"type": "words", "default": [], "not_a_switch": "an empty filter list"},
                    "b.no_record": {"type": "bool", "default": false},
                    "c.future": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/100", "until": "2026-12-20", "on_test": "tests/a.py"
                    },
                    "d.past_still_off": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/101", "until": "2026-12-10", "on_test": "tests/a.py"
                    },
                    "e.past_flipped_on": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/102", "until": "2026-12-10", "on_test": "tests/a.py"
                    },
                    "f.choice_off": {
                        "type": "choice", "default": "off", "choices": ["off", "warn"],
                        "off_because": "waiting", "off_class": "owner",
                        "flip_row": "task/103", "until": "2026-12-01", "on_test": "tests/a.py"
                    },
                    "trash.reap_apply": {
                        "type": "bool", "default": false,
                        "off_because": "dry run", "off_class": "deliberate",
                        "flip_row": "task/22364", "until": "2026-12-15", "on_test": "tests/a.py"
                    }
                }
            }"#,
        );
        let now_s = 1_797_163_200.0;
        let checked = std::cell::Cell::new(0);
        let live = |_prod: &str, key: &str| match key {
            "c.future" => {
                checked.set(checked.get() + 1);
                Some(Value::Bool(false))
            }
            "e.past_flipped_on" => Some(Value::Bool(true)),
            "d.past_still_off" => Some(Value::Bool(false)),
            _ => None,
        };
        let reading = evaluate_catalogs(&[("fleet", &cat)], &live, now_s, "test", "a tree").unwrap();
        assert_eq!(checked.get(), 1, "a future until must not hide the live state from the readiness meter");
        assert_eq!(reading.switches, 6, "not_a_switch is excluded from switch count");
        assert!(reading.readiness.iter().any(|r| r.key == "c.future" && r.since == ReadySince::Landing));
        assert!(!reading.readiness.iter().any(|r| r.key == "e.past_flipped_on"));
        assert!(reading.readiness.iter().any(|r| r.key == "trash.reap_apply" && matches!(r.since, ReadySince::Unknown(_))));
        let keys: Vec<(&str, &str)> = reading
            .overdue
            .iter()
            .map(|r| (r.key.as_str(), r.why.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("b.no_record", "no record"),
                ("d.past_still_off", "deliberate since 2026-12-10 (task/101)"),
                ("f.choice_off", "owner since 2026-12-01 (task/103)"),
                (
                    "trash.reap_apply",
                    "deliberate since 2026-12-03 (task/22364), grandfathered until 2026-12-15"
                ),
            ]
        );
    }

    #[test]
    fn readiness_uses_missing_words_and_never_ages_site_owner_or_superseded_switches() {
        let raw = r#"{"keys":{"events":{"type":"words","default":[],"off_because":"pilot",
            "off_class":"deliberate","flip_row":"task/100","until":"2026-12-20","on_test":"pilot.rs",
            "on_when":"receipt:all.json","on_when_by_word":{"read":"receipt:r.json","write":"receipt:w.json"}}}}"#;
        let catalog = catalog_from(raw);
        let partial = |_: &str, _: &str| Some(Value::Array(vec![Value::Str("read".into())]));
        let reading = evaluate_catalogs(&[("fleet", &catalog)], &partial, 1_797_163_200.0, "test", "a tree").unwrap();
        assert_eq!(reading.readiness, [OffSwitch {
            product: "fleet".into(), key: "events".into(), flip_row: "task/100".into(),
            word: Some("write".into()), since: ReadySince::Receipt("receipt:w.json".into()),
        }]);
        for class in ["site", "owner", "superseded"] {
            let entry = fleetd_infra::json::encode_compact_sorted(&serde_json::json!({
                "keys": {"off": {"type": "bool", "default": false, "off_because": "held",
                    "off_class": class, "flip_row": "task/100", "until": "2026-12-20", "on_test": "pilot.rs"}}
            })).unwrap();
            let catalog = catalog_from(&entry);
            let reading = evaluate_catalogs(&[("fab", &catalog)], &|_, _| Some(Value::Bool(false)), 1_797_163_200.0, "test", "a tree").unwrap();
            assert_eq!(reading.switches, 1);
            assert!(reading.readiness.is_empty(), "{class}");
        }
    }

    #[test]
    fn invalid_clock_fails_closed() {
        let cat = catalog_from(r#"{"keys": {}}"#);
        assert!(evaluate_catalogs(&[("fleet", &cat)], &|_, _| None, f64::NAN, "test", "a tree").is_err());
        assert!(evaluate_catalogs(&[("fleet", &cat)], &|_, _| None, -1.0, "test", "a tree").is_err());
    }

    #[test]
    fn the_overdue_switches_are_the_debt_of_a_box_that_builds_fleet_alone() {
        let global = std::env::temp_dir().join(format!("off-census-whose-debt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let settings = global.join("settings.json");
        let read = || evaluate_shipped(&SettingsDuty::with_homes(&global, None), 1_806_537_600.0).unwrap();
        for (said, builds) in [
            (r#"{"release.follow.repo":"~/src/fleet"}"#, "names its checkout"),
            (r#"{"release.follow.repo":"~/src/fleet"}"#, "names it by the setting's old name"),
            (r#"{"release.follow.repo":"~/src"#, "settings cut short"),
            (r#"{"release.follow.repo":7}"#, "a word that is no path"),
        ] {
            std::fs::write(&settings, said).unwrap();
            let reading = read();
            assert!(!reading.overdue.is_empty() && reading.plain().is_none(), "{builds}: the alarm went quiet");
            assert_eq!(reading.judged == Judged::BuildsFleet, said.contains("~/src/fleet"), "{builds}: {}", reading.judged);
        }
        // The file gone, its journal still there: settings were lost, this is no new install.
        std::fs::remove_file(&settings).unwrap();
        std::fs::write(global.join("settings-changes.jsonl"), "{}\n").unwrap();
        assert!(!read().overdue.is_empty(), "lost settings: the alarm went quiet");
        std::fs::remove_file(global.join("settings-changes.jsonl")).unwrap();
        for new in [None, Some("{}"), Some(r#"{"release.follow.repo":""}"#)] {
            if let Some(said) = new { std::fs::write(&settings, said).unwrap(); }
            let reading = read();
            assert_eq!(reading.overdue, [], "a new install ({new:?}) can decide none of these");
            assert!(reading.plain().is_some_and(|s| s.contains(" still off here (not judged here: ")), "{new:?}: {reading:?}");
        }
        std::fs::remove_dir_all(global).unwrap();
    }

    #[test]
    fn hook_opt_ins_count_as_live_only_when_configured() {
        let keys = [
            "assistant.command", "judge.pa_equivalents", "classbrief.pa_angle",
            "hub_cost.rewrite_grep_to_pa", "edit_check.extensions",
        ];
        // edit_check.command is NOT in this list: it ships "auto" (shipped_fleet.json, keys.edit_check.command),
        // so it is no longer an off setting that waits for somebody, and the test below counts only keys
        // that are still due at their shipped default.
        let global = std::env::temp_dir().join(format!("off-census-hooks-{}", std::process::id()));
        let site = global.join("cultures/example");
        std::fs::create_dir_all(&site).unwrap();
        let settings = global.join("settings.json");
        std::fs::write(&settings, r#"{"fleet.culture":"example","release.follow.repo":"~/fleet"}"#).unwrap();
        let duty = SettingsDuty::with_homes(&global, None);
        let read = || evaluate_shipped(&duty, 1_806_537_600.0).unwrap();
        let before = read();
        std::fs::write(site.join("settings.json"), r#"{
            "adds":{"assistant.command":["checker","inspect"],"judge.pa_equivalents":["Grep=checker grep"]},
            "edit_check.extensions":["rs"]
        }"#).unwrap();
        std::fs::write(&settings, r#"{"fleet.culture":"example","release.follow.repo":"~/fleet","classbrief.pa_angle":"read: checker inspect",
            "hub_cost.rewrite_grep_to_pa":true}"#).unwrap();
        let after = read();
        for key in keys {
            let overdue = |r: &CensusReading| r.overdue.iter().any(|row| row.product == "fleet" && row.key == key);
            assert!(!before.live.iter().any(|(p, k, w)| p == "fleet" && k == key && w.is_none()), "{key} must not count live at its shipped default");
            if key == "hub_cost.rewrite_grep_to_pa" {
                assert!(overdue(&before), "{key} must stay due at its shipped default");
            } else {
                assert!(!overdue(&before), "{key} is a host-only site value and must never count as overdue");
            }
            assert!(!overdue(&after), "{key} is configured but still charged");
            assert!(after.live.iter().any(|(p, k, w)| p == "fleet" && k == key && w.is_none()), "{key} missing from live");
        }
        std::fs::remove_dir_all(global).unwrap();
    }

    #[test]
    fn evaluate_shipped_reads_real_catalogs_and_respects_live_override() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-off-census-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"release.follow.repo": "~/fleet"}"#).unwrap();
        let now_s = 1_806_537_600.0;
        let duty_off = SettingsDuty::with_homes(&global, None);
        let before = evaluate_shipped(&duty_off, now_s).unwrap();
        assert!(before.switches >= 100, "expected shipped switches: {}", before.switches);
        assert!(
            before.overdue.iter().any(|r| r.key == "trash.reap_apply"),
            "trash.reap_apply should be overdue while off"
        );
        std::fs::write(global.join("settings.json"), r#"{"release.follow.repo": "~/fleet", "trash.reap_apply": true}"#).unwrap();
        let after = evaluate_shipped(&duty_off, now_s).unwrap();
        assert!(
            !after.overdue.iter().any(|r| r.key == "trash.reap_apply"),
            "flipping trash.reap_apply on live must clear it from overdue"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn evaluate_shipped_preloads_settings_layers_once_under_racy_settings() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-off-census-preload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let pad = "a".repeat(32 * 1024);
        let body = fleetd_infra::json::encode_compact_sorted(&serde_json::json!({
            "release.follow.repo": "~/fleet",
            "trash.reap_apply": true,
            "unused.pad": pad,
        }))
        .unwrap();
        std::fs::write(global.join("settings.json"), &body).unwrap();
        let duty = SettingsDuty::with_homes(&global, None);
        let now_s = 1_806_537_600.0;

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let reading = evaluate_shipped(&duty, now_s).unwrap();
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!reading.overdue.iter().any(|r| r.key == "trash.reap_apply"));
        assert!(
            delta < 256 * 1024,
            "evaluate_shipped over fresh 32 KiB settings.json must preload layers once (< 256 KiB, read {delta} B)"
        );
    }

    #[test]
    fn shipped_catalogs_have_no_unrecorded_default_off_switches() {
        let reading = evaluate_catalogs(
            &[("fleet", Catalog::cached_fleet().as_ref()), ("fab", Catalog::cached_fab().as_ref())],
            &|_, _| None,
            1_798_156_800.0,
            "shipped_fleet.json + shipped_fab.json",
            "shipped",
        )
        .unwrap();
        let unrecorded: Vec<String> = reading
            .overdue
            .into_iter()
            .filter(|r| r.why == "no record")
            .map(|r| format!("{} {}", r.product, r.key))
            .collect();
        assert!(
            unrecorded.is_empty(),
            "shipped catalogs (including settings_spec) have {} unrecorded falsy key(s): {unrecorded:?}",
            unrecorded.len()
        );
    }

    #[test]
    fn site_host_values_need_no_until_while_switches_still_do() {
        let cat = catalog_from(
            r#"{
                "keys": {
                    "map.box_map.url": {
                        "type": "text", "default": "",
                        "off_because": "host endpoint", "off_class": "site",
                        "flip_row": "task/22364", "on_test": "tests/a.rs"
                    },
                    "console.tailnet_peers": {
                        "type": "words", "default": [],
                        "off_because": "host peer IPs", "off_class": "site",
                        "flip_row": "task/22364", "on_test": "tests/a.rs"
                    },
                    "superfan.router_port": {
                        "type": "int", "default": 0,
                        "off_because": "host router port", "off_class": "site",
                        "flip_row": "task/22364", "on_test": "tests/a.rs"
                    },
                    "site.bool_no_until": {
                        "type": "bool", "default": false,
                        "off_because": "feature switch", "off_class": "site",
                        "flip_row": "task/22364", "on_test": "tests/a.rs"
                    },
                    "trial.no_until": {
                        "type": "words", "default": [],
                        "off_because": "pilot", "off_class": "trial",
                        "flip_row": "task/22364", "on_test": "tests/a.rs"
                    },
                    "deliberate.past_until": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/22364", "until": "2026-12-01", "on_test": "tests/a.rs"
                    },
                    "site.host_owed": {
                        "type": "text", "default": "",
                        "off_because": "host path", "off_class": "site",
                        "flip_row": "task/22364", "on_test": "OWED"
                    }
                }
            }"#,
        );
        let reading = evaluate_catalogs(&[("fleet", &cat)], &|_, _| None, 1_893_456_000.0, "test", "a tree").unwrap();
        assert_eq!(reading.switches, 7);
        let mut over: Vec<&str> = reading.overdue.iter().map(|r| r.key.as_str()).collect();
        over.sort_unstable();
        assert_eq!(
            over,
            vec!["deliberate.past_until", "site.bool_no_until", "site.host_owed", "trial.no_until"],
            "host-only site values without until must never be overdue; switches and OWED must stay overdue"
        );
    }
}
