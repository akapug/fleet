//! Shared by duty 14 (`fleet q stepins` in `fleetd-actuators`) and Home (signed in only, in
//! `fleetd-console`) so both surfaces read the exact same numbers. None of the owner's words (message
//! text or subject) are ever read, stored, or rendered here — only counts, dates, rates, and record IDs.

use crate::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Relative path under `<fleet_home>/_global` where `fleetd-hooks::secondtime` writes each judgment.
pub const LEDGER_REL: &str = ".state/second-time.jsonl";

/// Upper bound on `.state/second-time.jsonl` when read through the stat-keyed cache.
pub const MAX_BYTES: u64 = 16 << 20;

/// Default owner timezone when `clock.zone` is unset.
pub const DEFAULT_ZONE: &str = "America/Los_Angeles";

pub const JUDGE_NOTE: &str =
    "judge agrees with hand count in 51 of 56; 2 card-subject misreadings noted";

/// Compact form of [`JUDGE_NOTE`] for the one line on Home.
pub const JUDGE_NOTE_SHORT: &str =
    "judge agrees with hand count in 51 of 56; 2 card-subject misreadings noted";

/// Path to `<global>/.state/second-time.jsonl`.
pub fn ledger_path(global: &Path) -> PathBuf {
    global.join(LEDGER_REL)
}

/// Resolve `clock.zone` (default `America/Los_Angeles`) against `/usr/share/zoneinfo`, falling back to UTC.
pub fn owner_zone(setting: Option<&str>) -> (String, Zone) {
    let wanted = setting.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_ZONE);
    match Zone::load(Path::new("/usr/share/zoneinfo"), wanted) {
        Ok(zone) => (wanted.to_owned(), zone),
        Err(_) => ("UTC".to_owned(), Zone::utc()),
    }
}

/// Counts for a single day or a multi-day window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    pub messages: u64,
    /// Messages carrying a non-null `corrects_agent` judgment.
    pub corrects_judged: u64,
    pub corrects: u64,
    pub again: u64,
    /// Messages carrying a non-null `already_agreed` judgment.
    pub agreed_judged: u64,
    pub agreed: u64,
}

impl Bucket {
    fn add_row(&mut self, row: &Row) {
        self.messages += 1;
        if let Some(c) = row.corrects {
            self.corrects_judged += 1;
            if c {
                self.corrects += 1;
            }
        }
        if row.again {
            self.again += 1;
        }
        if let Some(a) = row.agreed {
            self.agreed_judged += 1;
            if a {
                self.agreed += 1;
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        self.messages += other.messages;
        self.corrects_judged += other.corrects_judged;
        self.corrects += other.corrects;
        self.again += other.again;
        self.agreed_judged += other.agreed_judged;
        self.agreed += other.agreed;
    }

    /// Format the `corrects_agent` count: `"not judged"` when no row in this bucket was judged (never `0`).
    pub fn format_corrects(&self) -> String {
        if self.corrects_judged == 0 {
            return "not judged".to_owned();
        }
        let rate = pct(self.corrects, self.corrects_judged);
        if self.corrects_judged == self.messages {
            format!("{} ({rate}%)", self.corrects)
        } else {
            format!("{} ({rate}% of {}/{} judged)", self.corrects, self.corrects_judged, self.messages)
        }
    }

    /// Format the "said something again" count and percentage of messages.
    pub fn format_again(&self) -> String {
        if self.messages == 0 {
            return "0".to_owned();
        }
        format!("{} ({}%)", self.again, pct(self.again, self.messages))
    }

    /// Format the `already_agreed` count: `"not judged"` when no row in this bucket was judged (never `0`).
    pub fn format_agreed(&self) -> String {
        if self.agreed_judged == 0 {
            return "not judged".to_owned();
        }
        self.agreed.to_string()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "messages": self.messages,
            "corrects": if self.corrects_judged == 0 { Value::String("not judged".into()) } else { json!(self.corrects) },
            "corrects_judged": self.corrects_judged,
            "corrects_text": self.format_corrects(),
            "again": self.again,
            "again_text": self.format_again(),
            "agreed": if self.agreed_judged == 0 { Value::String("not judged".into()) } else { json!(self.agreed) },
            "agreed_judged": self.agreed_judged,
            "agreed_text": self.format_agreed(),
        })
    }
}

/// One of the three newest step-ins, identified strictly by record id, day, and boolean flags (never words).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Newest {
    pub id: String,
    pub day: String,
    pub corrects: bool,
    pub again: bool,
    pub agreed: bool,
}

impl Newest {
    pub fn format_entry(&self) -> String {
        let mut flags = Vec::with_capacity(3);
        if self.corrects {
            flags.push("corrects");
        }
        if self.again {
            flags.push("again");
        }
        if self.agreed {
            flags.push("agreed");
        }
        format!("{} ({}, {})", self.id, self.day, flags.join(", "))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "day": self.day,
            "corrects": self.corrects,
            "again": self.again,
            "agreed": self.agreed,
        })
    }
}

/// Folded projection over `.state/second-time.jsonl`.
#[derive(Clone, Debug)]
pub struct Report {
    pub zone: String,
    pub total_messages: u64,
    pub today_label: String,
    pub window_from_label: String,
    pub today: Bucket,
    pub last7: Bucket,
    pub days: Vec<(String, Bucket)>,
    pub newest: Vec<Newest>,
}

struct Row {
    id: Option<String>,
    at: f64,
    day: i64,
    corrects: Option<bool>,
    again: bool,
    agreed: Option<bool>,
}

fn day_index(at: f64, zone: &Zone) -> i64 {
    let sec = at.floor() as i64;
    (sec + zone.offset_at(sec)).div_euclid(86_400)
}

fn day_label(day: i64) -> String {
    let (_, m, d) = civil_from_days(day);
    format!("{m:02}-{d:02}")
}

fn pct(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        0
    } else {
        ((part as f64) * 100.0 / (whole as f64)).round() as u64
    }
}

fn bool_field(v: &Value, key: &str) -> Option<bool> {
    match v.get(key) {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => Some(true),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

/// Fold raw `.state/second-time.jsonl` bytes with last-row-per-`id` winning, in `zone` as of `now_s`.
pub fn fold(bytes: &[u8], zone_name: &str, zone: &Zone, now_s: f64) -> Report {
    let mut last: BTreeMap<String, Row> = BTreeMap::new();
    for (idx, line) in bytes.split(|b| *b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(at) = v
            .get("at")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map(UtcTimestamp::as_unix_f64)
        else {
            continue;
        };
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let key = id.clone().unwrap_or_else(|| format!("\0line:{idx}"));
        let corrects = bool_field(&v, "corrects_agent");
        let agreed = bool_field(&v, "already_agreed");
        let again = v.get("outcome").and_then(Value::as_str) == Some("yes")
            || v.get("row").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        let day = day_index(at, zone);
        last.insert(key, Row { id, at, day, corrects, again, agreed });
    }

    let today_day = day_index(now_s, zone);
    let earliest_day = today_day - 6;
    let mut by_day: BTreeMap<i64, Bucket> = BTreeMap::new();
    let mut stepins_window: Vec<&Row> = Vec::new();
    let mut stepins_all: Vec<&Row> = Vec::new();

    for row in last.values() {
        by_day.entry(row.day).or_default().add_row(row);
        if row.id.is_some() && (row.corrects == Some(true) || row.again) {
            stepins_all.push(row);
            if row.day >= earliest_day && row.day <= today_day {
                stepins_window.push(row);
            }
        }
    }

    let mut last7 = Bucket::default();
    for (&day, bucket) in &by_day {
        if day >= earliest_day && day <= today_day {
            last7.merge(bucket);
        }
    }
    let today = by_day.get(&today_day).cloned().unwrap_or_default();

    let mut chosen = if stepins_window.is_empty() { stepins_all } else { stepins_window };
    chosen.sort_by(|a, b| {
        b.at.total_cmp(&a.at)
            .then_with(|| b.id.as_deref().unwrap_or("").cmp(a.id.as_deref().unwrap_or("")))
    });
    let newest = chosen
        .into_iter()
        .take(3)
        .filter_map(|r| {
            Some(Newest {
                id: r.id.clone()?,
                day: day_label(r.day),
                corrects: r.corrects == Some(true),
                again: r.again,
                agreed: r.agreed == Some(true),
            })
        })
        .collect();

    let days = by_day.into_iter().map(|(d, b)| (day_label(d), b)).collect();
    Report {
        zone: zone_name.to_owned(),
        total_messages: last.len() as u64,
        today_label: day_label(today_day),
        window_from_label: day_label(earliest_day),
        today,
        last7,
        days,
        newest,
    }
}

impl Report {
    /// Human-readable lines for `fleet q stepins` (counts, dates, rates, and record IDs only; no words).
    pub fn format_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.days.len() + 6);
        out.push(format!(
            "step-ins from {LEDGER_REL} (last row per id; {} messages; {})",
            self.total_messages, self.zone
        ));
        out.push(format!("note: {JUDGE_NOTE}"));
        out.push(format!(
            "last 7d ({}..{}): {} messages | corrects {} | again {} | had agreed {}",
            self.window_from_label,
            self.today_label,
            self.last7.messages,
            self.last7.format_corrects(),
            self.last7.format_again(),
            self.last7.format_agreed(),
        ));
        let newest = if self.newest.is_empty() {
            "none".to_owned()
        } else {
            self.newest.iter().map(Newest::format_entry).collect::<Vec<_>>().join(", ")
        };
        out.push(format!("newest 3 (by record id): {newest}"));
        out.push("per day:".to_owned());
        for (day, bucket) in &self.days {
            out.push(format!(
                "  {day}  {} messages | corrects {} | again {} | had agreed {}",
                bucket.messages,
                bucket.format_corrects(),
                bucket.format_again(),
                bucket.format_agreed(),
            ));
        }
        out
    }

    /// Structured JSON for `fleet q stepins --json` and Home's signed-in fact (zero words).
    pub fn to_json(&self) -> Value {
        let days: Vec<Value> = self
            .days
            .iter()
            .map(|(day, b)| {
                let mut obj = b.to_json();
                if let Some(map) = obj.as_object_mut() {
                    map.insert("day".into(), json!(day));
                }
                obj
            })
            .collect();
        let newest: Vec<Value> = self.newest.iter().map(Newest::to_json).collect();
        json!({
            "zone": self.zone,
            "total_messages": self.total_messages,
            "note": JUDGE_NOTE,
            "note_short": JUDGE_NOTE_SHORT,
            "today_day": self.today_label,
            "window_from": self.window_from_label,
            "today": self.today.to_json(),
            "last7": self.last7.to_json(),
            "newest": newest,
            "days": days,
        })
    }
}

/// Relative path under `<fleet_home>/_global` where `rules/said_done.ts` records promises made by agents.
pub const SAID_DONE_REL: &str = ".state/said-done.jsonl";

/// Upper bound on `.state/said-done.jsonl` when read for open owner promises (ledger trims under 4 MiB).
pub const SAID_DONE_MAX_BYTES: u64 = 8 << 20;

pub const PROMISE_MIN_AGE_S: f64 = 2.0 * 3600.0;

pub const PROMISE_MAX_AGE_S: f64 = 3.0 * 86_400.0;

pub const PROMISE_MAX_SHOWN: usize = 5;

/// Path to `<global>/.state/said-done.jsonl`.
pub fn said_done_path(global: &Path) -> PathBuf {
    global.join(SAID_DONE_REL)
}

/// One open promise an agent made to the owner (`to_owner == true`, state `waiting` or `unstarted`,
/// age between 2 hours and 3 days, neither `started` nor `answered` in a later turn).
#[derive(Clone, Debug, PartialEq)]
pub struct OwnerPromise {
    pub id: String,
    pub seat: String,
    pub at: f64,
    pub age_s: u64,
    pub state: String,
    pub sentence: String,
}

/// Format an open promise's age concisely (`2h`, `5h`, `1d`, `2d 4h`).
pub fn format_promise_age(age_s: u64) -> String {
    if age_s >= 86_400 {
        let d = age_s / 86_400;
        let h = (age_s % 86_400) / 3600;
        if h > 0 { format!("{d}d {h}h") } else { format!("{d}d") }
    } else if age_s >= 3600 {
        format!("{}h", age_s / 3600)
    } else {
        format!("{}m", (age_s / 60).max(1))
    }
}

/// Fold `<global>/.state/said-done.jsonl` bytes (optionally starting at `start > 0` from a tail read, skipping
/// the cut leading line) into per-seat open promises made to the owner.
pub fn fold_owner_promises_tail(
    bytes: &[u8],
    start: u64,
    seat_filter: Option<&str>,
    now_s: f64,
) -> BTreeMap<String, Vec<OwnerPromise>> {
    let slice = if start > 0 {
        bytes.iter().position(|&b| b == b'\n').map_or(&[][..], |pos| &bytes[pos + 1..])
    } else {
        bytes
    };
    fold_owner_promises(slice, seat_filter, now_s)
}

/// Fold `<global>/.state/said-done.jsonl` bytes into per-seat lists of open promises made to the owner
/// (`to_owner: true`, state `waiting` or `unstarted`, age in `[2h, 3d]`, newest first, capped at 5 per seat).
/// When `seat_filter` is `Some(seat)`, only that seat's entries are retained.
pub fn fold_owner_promises(
    bytes: &[u8],
    seat_filter: Option<&str>,
    now_s: f64,
) -> BTreeMap<String, Vec<OwnerPromise>> {
    struct SaidEntry {
        seat: String,
        at: f64,
        state: String,
        sentence: String,
    }
    let mut said: BTreeMap<String, SaidEntry> = BTreeMap::new();
    let mut closed: BTreeSet<String> = BTreeSet::new();

    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(kind) = v.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = v.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        match kind {
            "said" => {
                if v.get("to_owner") != Some(&Value::Bool(true)) {
                    continue;
                }
                let Some(seat) = v.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if let Some(want) = seat_filter {
                    if seat != want {
                        continue;
                    }
                }
                let Some(at) = crate::json::py_float(v.get("at")).filter(|t| t.is_finite()) else {
                    continue;
                };
                let Some(state) = v.get("state").and_then(Value::as_str) else {
                    continue;
                };
                let sentence = v
                    .get("sentence")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("");
                if sentence.is_empty() {
                    continue;
                }
                said.insert(
                    id.to_owned(),
                    SaidEntry {
                        seat: seat.to_owned(),
                        at,
                        state: state.to_owned(),
                        sentence: sentence.to_owned(),
                    },
                );
            }
            "started" | "answered" | "resolved" => {
                closed.insert(id.to_owned());
            }
            _ => {}
        }
    }

    let mut by_seat: BTreeMap<String, Vec<OwnerPromise>> = BTreeMap::new();
    for (id, entry) in said {
        if closed.contains(&id) {
            continue;
        }
        if entry.state != "waiting" && entry.state != "unstarted" {
            continue;
        }
        let age = now_s - entry.at;
        if !(PROMISE_MIN_AGE_S..=PROMISE_MAX_AGE_S).contains(&age) {
            continue;
        }
        by_seat.entry(entry.seat.clone()).or_default().push(OwnerPromise {
            id,
            seat: entry.seat,
            at: entry.at,
            age_s: age.max(0.0) as u64,
            state: entry.state,
            sentence: entry.sentence,
        });
    }

    for list in by_seat.values_mut() {
        list.sort_by(|a, b| b.at.total_cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
        list.truncate(PROMISE_MAX_SHOWN);
    }
    by_seat
}

pub fn format_prompt_promises_note(promises: &[OwnerPromise]) -> Option<String> {
    if promises.is_empty() {
        return None;
    }
    let items: Vec<String> = promises
        .iter()
        .take(PROMISE_MAX_SHOWN)
        .map(|p| format!("- ({} ago, {}) {}", format_promise_age(p.age_s), p.state, p.sentence))
        .collect();
    Some(format!(
        "[fleet open promises] Your promises to the owner from the last 3 days still waiting or unstarted (>2h):\n{}",
        items.join("\n")
    ))
}
