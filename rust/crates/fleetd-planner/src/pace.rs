//! WHERE THE NUMBERS COME FROM. The collector's sanitized rows (`planpace.usage_dir`, one file per Pacific day), read from a
//! cursor per day file the resident holds (a file first seen is read from its last `planpace.first_read_bytes`, then only
//! what was appended); the limits record (`planpace.limits_file`, `limits.per_minute`: the key's all-model limit and each
//! family's uncached-input and output limits); the seat register's records (`planpace.key_fields` name the key a seat draws
//! on); the controller's kept targets (`planpace.state_file`). No vendor is called.
//!
//! UNKNOWN, never 0: an unreadable shelf or register, a family whose newest row is older than `planpace.max_age_s`, no whole
//! minute, a missing provider limit, fewer than `planpace.error_min_calls` calls.

use crate::settings::Settings;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use fleetd_infra::json::truthy_opt as truthy;

pub mod replay;

/// Collector usage field -> the provider's per-minute limit field. Cached input never substitutes for uncached input.
const AXES: [(&str, &str, &str); 2] = [
    ("in_uncached", "uncached_input_tokens", "uncached input tokens"),
    ("out_total", "output_tokens", "output tokens"),
];
/// The key's all-model total per minute, cached input included: the one input of the fair share, never a target input.
const KEY_AXIS: &str = "all_total";
const KEY_LIMIT_FIELD: &str = "total_tokens_all_models_including_cached";
const NO_SEAT_CENSUS: &str = "fresh seatlive census UNKNOWN";

#[derive(Clone, Debug)]
pub struct Knobs {
    pub window_s: f64,
    pub max_age_s: f64,
    pub refresh_s: f64,
    pub first_read_bytes: u64,
    pub skip_agents: Vec<String>,
    pub fair_minutes: i64,
    pub fair_delay_max_s: f64,
    pub cut_share: f64,
    pub share_hold: f64,
    pub min_calls: f64,
    pub raise_share: f64,
    pub step_s: f64,
    pub step_up: i64,
    pub target_cut: f64,
    pub target_max: i64,
    pub death_scan_age_s: f64,
    pub death_marks: Vec<String>,
    pub tail_bytes: u64,
    /// How old a seat's free-slots memo may be and still count its builders (`stopguard.slots_memo_s`).
    pub memo_s: f64,
    pub key_fields: Vec<String>,
    pub limits_file: PathBuf,
    pub usage_dir: PathBuf,
    pub state_file: PathBuf,
    /// The bound each read of the limits record, a provider card and the kept targets is held to.
    pub record_max_bytes: u64,
}

impl Knobs {
    pub fn of(root: &Path, s: &Settings) -> Knobs {
        let path = |key: &str| {
            let text = s.text(key).replace("{global}", &root.to_string_lossy());
            root.join(text)
        };
        let list = |key: &str| match s.get(key) {
            Value::Array(items) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        Knobs {
            window_s: number(s, "planpace.error_window_s", 600.0),
            max_age_s: number(s, "planpace.max_age_s", 300.0),
            refresh_s: number(s, "planpace.refresh_s", 15.0),
            first_read_bytes: number(s, "planpace.first_read_bytes", 8_388_608.0).max(0.0) as u64,
            skip_agents: list("planpace.skip_agents"),
            fair_minutes: (number(s, "planpace.fair_minutes", 2.0) as i64).max(1),
            fair_delay_max_s: number(s, "planpace.fair_delay_max_s", 20.0),
            cut_share: number(s, "planpace.headroom_cut_share", 0.85),
            share_hold: number(s, "planpace.error_share_hold", 0.03),
            min_calls: number(s, "planpace.error_min_calls", 50.0),
            raise_share: number(s, "planpace.headroom_raise_share", 0.7),
            step_s: number(s, "planpace.target_step_s", 60.0),
            step_up: number(s, "planpace.target_step_up", 2.0) as i64,
            target_cut: number(s, "planpace.target_cut", 0.8),
            target_max: number(s, "planpace.target_max", 64.0) as i64,
            death_scan_age_s: number(s, "planpace.death_scan_age_s", 14400.0),
            death_marks: list("planpace.death_marks"),
            tail_bytes: number(s, "subagent_cap.tail_bytes", 65536.0).max(0.0) as u64,
            memo_s: number(s, "stopguard.slots_memo_s", 300.0),
            key_fields: list("planpace.key_fields"),
            limits_file: path("planpace.limits_file"),
            usage_dir: path("planpace.usage_dir"),
            state_file: path("planpace.state_file"),
            record_max_bytes: number(s, "planpace.record_max_bytes", 1_048_576.0).max(0.0) as u64,
        }
    }
}

/// `float(settings.or_default(key, default))`, the default where that raises.
fn number(s: &Settings, key: &str, default: f64) -> f64 {
    match s.get(key) {
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::Bool(b) => f64::from(u8::from(b)),
        Value::String(t) => t.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// One collector row inside the window.
#[derive(Clone, Debug)]
struct Row {
    at: f64,
    seat: String,
    model: String,
    refused: bool,
    uncached: i64,
    output: i64,
    /// `in_total + out_total`, or None when either is not a known count (never a made-up 0).
    all: Option<i64>,
    named: Option<String>,
    latency_ms: Option<f64>,
    overload: bool,
}

impl Row {
    fn axis(&self, axis: &str) -> i64 {
        if axis == "in_uncached" {
            self.uncached
        } else {
            self.output
        }
    }

    fn minute(&self) -> i64 {
        (self.at / 60.0).floor() as i64
    }
}

#[derive(Default)]
struct Shelf {
    cursors: BTreeMap<PathBuf, (u64, u64)>,
    rows: Vec<Row>,
    seats: BTreeSet<String>,
    more: bool,
}

impl Shelf {
    /// Read what was appended since the last call and keep the rows no older than `now - keep_s`. Any error but an absent
    /// file is the shelf's, so a permissions fault reads UNKNOWN.
    fn refresh(&mut self, now: f64, keep_s: f64, k: &Knobs) -> Result<(), String> {
        let floor = now - keep_s;
        self.more = false;
        let files = day_files(&k.usage_dir, now);
        for path in &files {
            let mut file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
            if !meta.is_file() {
                return Err(format!("{}: not a regular file", path.display()));
            }
            let (ino, size) = (meta.ino(), meta.len());
            let mut cut = false;
            let offset = match self.cursors.get(path) {
                Some(&(i, off)) if i == ino && off <= size => off,
                _ => {
                    let off = size.saturating_sub(k.first_read_bytes);
                    cut = off > 0; // the first line is cut mid-record
                    off
                }
            };
            let want = (size - offset).min(k.first_read_bytes);
            let mut body = Vec::new();
            file.seek(SeekFrom::Start(offset))
                .and_then(|_| file.take(want).read_to_end(&mut body))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let end = body.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            let advance = if end == 0 && size - offset > want { body.len() as u64 } else { end as u64 };
            self.cursors.insert(path.clone(), (ino, offset + advance));
            self.more |= k.first_read_bytes > 0 && offset + advance < size;
            let mut lines = body[..end].split(|b| *b == b'\n');
            if cut {
                lines.next();
            }
            for line in lines {
                if let Some(row) = take(line, &k.skip_agents) {
                    self.rows.push(row);
                }
            }
        }
        self.rows.retain(|r| r.at >= floor);
        self.seats = self.rows.iter().map(|r| r.seat.clone()).collect();
        self.cursors.retain(|p, _| files.contains(p));
        Ok(())
    }
}

/// The day files that can hold the window: the collector names a file by its Pacific day, so the UTC day either side is read
/// too and every row is kept or dropped by its own timestamp.
fn day_files(dir: &Path, now: f64) -> Vec<PathBuf> {
    let raw_day = (now / 86400.0).floor();
    if !raw_day.is_finite() || !(-3_652_425.0..=3_652_425.0).contains(&raw_day) {
        return Vec::new();
    }
    let day = raw_day as i64;
    (-1..=1)
        .map(|step| {
            let (y, m, d) = fleetd_infra::time::civil_from_days(day + step);
            dir.join(format!("{y:04}-{m:02}-{d:02}.jsonl"))
        })
        .collect()
}

/// A collector token count: a nonnegative integer, not a boolean or a float.
fn known_tokens(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64).filter(|n| *n >= 0)
}

/// Python's `int(row.get(axis) or 0)`, 0 where it raises.
fn int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)).unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn take(line: &[u8], skip: &[String]) -> Option<Row> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let row: Map<String, Value> = fleetd_infra::json::decode(line).ok()?;
    let at = row.get("timestamp").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc)?.as_unix_f64();
    let seat = row.get("seat").and_then(Value::as_str)?.to_owned();
    let agent = row.get("user_agent").map(py_str).unwrap_or_default();
    if skip.iter().any(|p| agent.starts_with(p.as_str())) {
        return None; // a probe or a smoke, not a seat's traffic
    }
    let refused = row.get("status").and_then(Value::as_f64) == Some(429.0);
    let body = row.get("fail_body").map(py_str).unwrap_or_default();
    let all = match (known_tokens(row.get("in_total")), known_tokens(row.get("out_total"))) {
        (Some(i), Some(o)) => Some(i.saturating_add(o)),
        _ => None,
    };
    Some(Row {
        at,
        seat,
        model: row.get("model").map(py_str).unwrap_or_default(),
        refused,
        uncached: int_or_zero(row.get("in_uncached")),
        output: int_or_zero(row.get("out_total")),
        all,
        named: refused.then(|| named(&body)),
        latency_ms: row.get("latency_ms").filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|l| *l > 0.0),
        overload: refused && overload(&body),
    })
}

/// `str(value or "")` for the text fields a row carries.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null | Value::Bool(false) => String::new(),
        other => other.to_string(),
    }
}

fn named(body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let b = lower.as_bytes();
    let mut from = 0;
    while let Some(i) = lower[from..].find("limit:").map(|i| i + from) {
        from = i + 1;
        let mut j = i + 6;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let digits = j;
        while j < b.len() && (b[j].is_ascii_digit() || b[j] == b',') {
            j += 1;
        }
        if !b[digits..j].iter().any(u8::is_ascii_digit) || j >= b.len() || !b[j].is_ascii_whitespace() {
            continue;
        }
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let words = j;
        while j < b.len() && (b[j].is_ascii_lowercase() || b[j] == b' ') {
            j += 1;
        }
        let mut k = j;
        while k < b.len() && b[k].is_ascii_whitespace() {
            k += 1;
        }
        if j == words || k >= b.len() || b[k] != b'/' {
            continue;
        }
        k += 1;
        while k < b.len() && b[k].is_ascii_whitespace() {
            k += 1;
        }
        if lower[k..].starts_with("minute") {
            return format!("{}/minute", lower[words..j].trim());
        }
    }
    if lower.contains("overload") { "overloaded" } else { "unnamed" }.to_owned()
}

fn overload(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let model_limit = ["uncached input tokens/minute", "output tokens/minute"].iter().any(|w| lower.contains(w))
        && lower.contains("limit:");
    let word = lower.match_indices("overloaded").any(|(i, w)| {
        let before = lower[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let after = lower[i + w.len()..].chars().next().is_none_or(|c| !c.is_alphanumeric() && c != '_');
        before && after
    });
    !model_limit && word
}

/// The limits record (`limits.per_minute`): its provider word, each family's model, each family's two axis limits, and the
/// key's all-model limit.
#[derive(Clone, Debug, Default)]
struct Limits {
    provider: Option<String>,
    known: Vec<(String, Option<String>)>,
    axes: BTreeMap<String, BTreeMap<&'static str, Option<f64>>>,
    key: Option<f64>,
}

impl Limits {
    /// The limits a key is judged by: this record when every seat of the key names its provider (and for a record that
    /// names none), else NO limit. A limit is a vendor's word about its own keys; held against the seats of another
    /// vendor it would slow or refuse a seat for a number nobody set it, and a key of seats that name no provider is
    /// UNKNOWN rather than someone else's number.
    fn of_key(&self, seats: &BTreeMap<String, Value>) -> Limits {
        let own = |r: &Value| r.get("provider").and_then(Value::as_str) == self.provider.as_deref();
        if self.provider.is_none() || seats.values().all(own) {
            return self.clone();
        }
        Limits { provider: self.provider.clone(), known: self.known.clone(), ..Limits::default() }
    }
}

/// The seats by the key each draws on, with their records: a seat whose record names no key is a key of its own.
fn keys_of<'a>(names: impl Iterator<Item = &'a String>, members: &BTreeMap<String, Value>, k: &Knobs) -> BTreeMap<String, BTreeMap<String, Value>> {
    let mut keys: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for seat in names.collect::<BTreeSet<_>>() {
        let record = members.get(seat);
        let label = key_of(record, &k.key_fields).map_or_else(|| seat.clone(), |v| v.join("/"));
        keys.entry(label).or_default().insert(seat.clone(), record.cloned().unwrap_or_else(|| json!({})));
    }
    keys
}

fn positive(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| v.is_number()).and_then(Value::as_f64).filter(|n| *n > 0.0)
}

fn read_card(path: &Path, max_bytes: u64) -> Result<Option<Limits>, String> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, max_bytes) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} did not read ({e})", path.display())),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{} does not read ({e})", path.display()))?;
    let provider = doc.get("provider").and_then(Value::as_str).map(str::to_owned);
    let Some(per) = doc.get("limits").and_then(|l| l.get("per_minute")).and_then(Value::as_object) else {
        return Ok(Some(Limits { provider, ..Limits::default() }));
    };
    let mut out = Limits { provider, key: positive(per.get(KEY_LIMIT_FIELD)), ..Limits::default() };
    for (name, row) in per {
        let Some(row) = row.as_object() else { continue };
        let model = row.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned);
        out.known.push((name.clone(), model));
        out.axes.insert(name.clone(), AXES.iter().map(|(axis, field, _)| (*axis, positive(row.get(*field)))).collect());
    }
    Ok(Some(out))
}

/// A card's per-minute families: each family's name and the model it names, if any.
pub(crate) type Families = Vec<(String, Option<String>)>;

pub(crate) fn card_families(path: &Path, max_bytes: u64) -> Result<Option<Families>, String> {
    Ok(read_card(path, max_bytes)?.map(|card| card.known))
}

pub(crate) type AxisLimits = BTreeMap<String, (Option<f64>, Option<f64>)>;

pub(crate) fn card_axes(path: &Path, max_bytes: u64) -> Result<Option<(Families, AxisLimits)>, String> {
    Ok(read_card(path, max_bytes)?.map(|card| {
        let limits = card.axes.iter().map(|(family, a)| {
            (family.clone(), (a.get(AXES[0].0).copied().flatten(), a.get(AXES[1].0).copied().flatten()))
        }).collect();
        (card.known, limits)
    }))
}

/// The MODEL FAMILY a usage row belongs to: the provider card's family naming that model, else the family whose name
/// is in the model's (`flash` in `morph-dsv41flash-1017`), else the model itself.
pub(crate) fn model_family(model: &str, known: &[(String, Option<String>)]) -> String {
    if let Some((name, _)) = known.iter().find(|(_, m)| m.as_deref() == Some(model)) {
        return name.clone();
    }
    let lower = model.to_lowercase();
    if let Some((name, _)) = known.iter().find(|(n, _)| !n.is_empty() && lower.contains(&n.to_lowercase())) {
        return name.clone();
    }
    if model.is_empty() { "unknown".into() } else { model.to_owned() }
}

/// The plan key a seat record draws on: the values of `planpace.key_fields`, or None when any is missing.
fn key_of(record: Option<&Value>, fields: &[String]) -> Option<Vec<String>> {
    let rec = record?;
    let values: Option<Vec<String>> = fields
        .iter()
        .map(|f| rec.get(f).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_owned))
        .collect();
    values.filter(|v| !v.is_empty())
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(v[n / 2]),
        _ => Some((v[n / 2 - 1] + v[n / 2]) / 2.0),
    }
}

/// Python's `round(x, digits)`: correctly rounded on the binary value, as Rust's own decimal formatting is.
fn round_to(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// A number as JSON: an integral value as an integer (Python's ints stay ints), else a float.
fn num(x: f64) -> Value {
    json!(x)
}

fn peak_share(tokens: &Value) -> Option<f64> {
    if !truthy(tokens.get("fresh")) || !truthy(tokens.get("minutes")) {
        return None;
    }
    tokens
        .get("axes")
        .and_then(Value::as_object)?
        .values()
        .filter_map(|axis| {
            let limit = axis.get("limit").and_then(Value::as_f64).filter(|l| *l != 0.0)?;
            let max = axis.get("max").and_then(Value::as_f64)?;
            Some(max / limit)
        })
        .reduce(f64::max)
}

pub fn seat_shares(held: &Value, now: f64, k: &Knobs) -> BTreeMap<String, f64> {
    if truthy(held.get("error")) {
        return BTreeMap::new();
    }
    let at = held.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    if now - at >= k.refresh_s.max(120.0) && now - at > k.max_age_s {
        return BTreeMap::new();
    }
    let mut out = BTreeMap::new();
    for got in held.get("keys").and_then(Value::as_object).into_iter().flat_map(|m| m.values()) {
        for (seat, family) in got.get("seat_family").and_then(Value::as_object).into_iter().flatten() {
            let Some(family) = family.as_str() else { continue };
            let tokens = got.get("families").and_then(|f| f.get(family)).map(|f| &f["tokens"]).unwrap_or(&Value::Null);
            if let Some(share) = peak_share(tokens) {
                out.insert(seat.clone(), share);
            }
        }
    }
    out
}

/// The key's all-model total over whole minutes, or None when a completed total is missing.
fn key_minutes(rows: &[&Row], first: i64, last: i64, limit: Option<f64>) -> Option<Value> {
    let done: Vec<&&Row> = rows.iter().filter(|r| (first..=last).contains(&r.minute())).collect();
    if done.is_empty() || done.iter().any(|r| r.all.is_none()) {
        return None;
    }
    let mut minutes: BTreeMap<i64, i64> = (first..=last).map(|m| (m, 0)).collect();
    for r in done {
        let entry = minutes.entry(r.minute()).or_default();
        *entry = entry.saturating_add(r.all.unwrap_or_default());
    }
    let per: Vec<f64> = minutes.values().map(|v| *v as f64).collect();
    Some(json!({"axis": KEY_AXIS, "minutes": per.len(), "median": median(per.clone()),
                "max": per.iter().copied().fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v)))),
                "limit": limit}))
}

fn fair_pace(rows: &[&Row], last: i64, limit: Option<f64>, k: &Knobs) -> Option<Value> {
    let minutes = k.fair_minutes;
    let first = last - minutes + 1;
    let span: Vec<&&Row> = rows.iter().filter(|r| (first..=last).contains(&r.minute())).collect();
    let limit = limit?;
    if span.is_empty() || span.iter().any(|r| r.all.is_none()) {
        return None;
    }
    struct Seat {
        tokens: i64,
        calls: u64,
        refused: u64,
        latencies: Vec<f64>,
    }
    let mut seats: BTreeMap<&str, Seat> = BTreeMap::new();
    for r in span {
        let s = seats.entry(&r.seat).or_insert(Seat { tokens: 0, calls: 0, refused: 0, latencies: Vec::new() });
        s.tokens = s.tokens.saturating_add(r.all.unwrap_or_default());
        s.calls += 1;
        if r.refused {
            s.refused += 1;
        } else if let Some(l) = r.latency_ms {
            s.latencies.push(l / 1000.0);
        }
    }
    let per = minutes as f64;
    let key_rate = seats.values().map(|s| s.tokens as f64).sum::<f64>() / per;
    let pressed = key_rate >= limit * k.cut_share;
    let demand: BTreeMap<&str, f64> =
        seats.iter().map(|(n, s)| (*n, if s.refused > 0 { f64::INFINITY } else { s.tokens as f64 / per })).collect();
    let mut pending: Vec<&str> = seats.keys().copied().collect();
    pending.sort_by(|a, b| demand[a].total_cmp(&demand[b]).then(a.cmp(b)));
    let (mut share, mut budget): (BTreeMap<&str, f64>, f64) = (BTreeMap::new(), limit);
    while !pending.is_empty() {
        let equal = budget / pending.len() as f64;
        if demand[pending[0]] <= equal {
            let name = pending.remove(0);
            share.insert(name, demand[name]);
            budget -= demand[name];
            continue;
        }
        for name in &pending {
            share.insert(name, equal);
        }
        break;
    }
    let most = k.fair_delay_max_s;
    let mut out = Map::new();
    for (name, s) in &seats {
        let rate = s.tokens as f64 / per;
        let mine = share[name];
        let paced = pressed && rate > mine;
        let latency = (!s.latencies.is_empty()).then(|| s.latencies.iter().sum::<f64>() / s.latencies.len() as f64);
        let lat = latency.filter(|l| *l != 0.0);
        let delay = match lat {
            Some(l) if paced && mine > 0.0 => most.min((rate / mine - 1.0) * l),
            Some(_) if paced => most,
            _ => 0.0,
        };
        out.insert(
            (*name).to_owned(),
            json!({"rate": num(rate), "share": num(mine), "calls": s.calls, "refused": s.refused, "latency_s": latency,
                   "delay_s": round_to(delay.max(0.0), 1), "paced": paced}),
        );
    }
    Some(json!({"first": first, "last": last, "minutes": minutes, "limit": num(limit), "key_rate": num(key_rate),
                "pressed": pressed, "seats": out}))
}

/// One family's provider axes over each whole minute from `first` to `last`, empty minutes included.
fn token_minutes(rows: &[&Row], first: i64, last: i64, limits: Option<&BTreeMap<&'static str, Option<f64>>>) -> Value {
    let mut axes = Map::new();
    for (axis, _, _) in AXES {
        let mut minutes: BTreeMap<i64, i64> = (first..=last).map(|m| (m, 0)).collect();
        for r in rows {
            if let Some(v) = minutes.get_mut(&r.minute()) {
                *v = v.saturating_add(r.axis(axis));
            }
        }
        let per: Vec<f64> = minutes.values().map(|v| *v as f64).collect();
        let max = per.iter().copied().fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
        let limit = limits.and_then(|l| l.get(axis).copied().flatten());
        axes.insert(axis.into(), json!({"axis": axis, "minutes": per.len(), "median": median(per), "max": max, "limit": limit}));
    }
    Value::Object(axes)
}

/// The controller's kept targets ({key label: {family: {target, changed_at, why}}}), re-read when the file moves.
#[derive(Default)]
struct Targets {
    doc: Map<String, Value>,
    stamp: Option<(u64, i64, i64)>,
}

impl Targets {
    /// The kept targets: none when no file is there; a file that is there and does not read (or is no object) is an error,
    /// said, never the targets held before it nor none.
    fn load(&mut self, path: &Path, max_bytes: u64) -> Result<&Map<String, Value>, String> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (self.doc, self.stamp) = (Map::new(), None);
                return Ok(&self.doc);
            }
            Err(e) => return Err(format!("{} did not read ({e})", path.display())),
        };
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        let stamp = Some((meta.ino(), meta.mtime(), meta.mtime_nsec()));
        if stamp != self.stamp {
            let (bytes, _) = fleetd_infra::fs::read_no_follow(path, max_bytes, false)
                .map_err(|e| format!("{} did not read ({e})", path.display()))?;
            let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{} does not read ({e})", path.display()))?;
            let Value::Object(doc) = doc else { return Err(format!("{} holds no object", path.display())) };
            (self.doc, self.stamp) = (doc, stamp);
        }
        Ok(&self.doc)
    }

    fn save(&mut self, path: &Path, doc: Map<String, Value>) {
        let mut bytes = Value::Object(doc.clone()).to_string().into_bytes();
        bytes.push(b'\n');
        let written = path.parent().map_or(Ok(()), fleetd_infra::fs::create_private_dirs).is_ok()
            && fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).is_ok();
        let stamp = std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| (m.ino(), m.mtime(), m.mtime_nsec()));
        self.doc = doc;
        if written {
            self.stamp = stamp;
        }
    }

    /// Hold `doc` as the kept targets without writing it (a round that moved nothing still holds what it judged).
    fn hold(&mut self, doc: Map<String, Value>) {
        self.doc = doc;
    }
}

pub struct Census {
    /// Where the memos are (`planner.slots_dir`), and the bound each read is held to (`planner.slots_memo_max_bytes`).
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub stopped: BTreeSet<String>,
}

/// One seat's fresh memo as the census counts it: its running builders and the session transcript it names.
pub struct SeatMemo {
    pub running: Option<i64>,
    /// How many of `running` only wait for a machine; None where the memo does not say.
    pub waiting: Option<i64>,
    /// How many of `running` fleet itself started (`Resident::helpers`); the rest are the seat's own subagents.
    pub helpers: i64,
    pub transcript: Option<String>,
}

pub fn memo_path(dir: &Path, seat: &str) -> PathBuf {
    let safe: String = seat.to_lowercase().chars().filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_')).collect();
    dir.join(format!("{}{}.json", crate::reading::MEMO_PREFIX, if safe.is_empty() { "seat" } else { &safe }))
}

impl Census {
    pub fn fresh(&self, seat: &str, now: f64, k: &Knobs) -> Option<SeatMemo> {
        let path = std::fs::canonicalize(memo_path(&self.dir, seat)).ok()?;
        let bytes = fleetd_infra::filecache::read_bounded(&path, self.max_bytes).ok()?;
        let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
        if doc["seat"].as_str().map(str::to_lowercase) != Some(seat.to_lowercase()) || !fleetd_infra::json::py_eq_int(doc.get("v"), 1) {
            return None;
        }
        let at = doc["at"].as_f64()?;
        if !(0.0..k.memo_s).contains(&(now - at)) {
            return None;
        }
        let running = doc["running"].as_i64().filter(|_| doc["running"].is_i64() || doc["running"].is_u64());
        let transcript = doc["subagents"]["transcript_path"].as_str().filter(|t| !t.is_empty()).map(str::to_owned);
        Some(SeatMemo { running, waiting: doc["waiting"].as_i64(), helpers: doc["helpers"].as_i64().unwrap_or(0), transcript })
    }

    /// The seats among `seats` with no fresh memo at `now`: the ones a process census is asked about.
    pub fn unproven(&self, seats: impl IntoIterator<Item = String>, now: f64, k: &Knobs) -> Vec<String> {
        seats.into_iter().filter(|s| self.fresh(s, now, k).is_none()).collect()
    }
}

/// Cached death scan state for one builder transcript. A replacement can preserve size and mtime.
struct SeenLane {
    stamp: fleetd_infra::filecache::FileStamp,
    probe: Option<fleetd_infra::filecache::AppendProbe>,
    died: Option<(f64, u64)>, // time and first byte of the error record
}

#[derive(Default)]
struct Lanes {
    seen: std::collections::HashMap<PathBuf, SeenLane>,
}

impl Lanes {
    fn read(&mut self, running: Option<i64>, transcript: Option<&str>, now: f64, k: &Knobs) -> (Option<i64>, Vec<f64>) {
        let Some(running) = running.filter(|n| *n >= 0) else { return (None, Vec::new()) };
        let Some(transcript) = transcript.filter(|t| !t.is_empty()) else { return (Some(running), Vec::new()) };
        let transcript = std::fs::canonicalize(transcript).unwrap_or_else(|_| PathBuf::from(transcript));
        let Some(session) = transcript.to_str().and_then(|t| t.strip_suffix(".jsonl")) else { return (Some(running), Vec::new()) };
        let age_cap = k.window_s.max(k.death_scan_age_s);
        let base = Path::new(session).join("subagents");
        let mut folders = vec![base.clone()];
        match std::fs::read_dir(base.join("workflows")) {
            Ok(entries) => {
                for e in entries.flatten() {
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        folders.push(e.path());
                    }
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
            Err(_) => return (None, Vec::new()),
        }
        let (mut deaths, mut kept) = (Vec::new(), BTreeSet::new());
        for folder in folders {
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return (None, Vec::new()),
            };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !(name.starts_with("agent-") && name.ends_with(".jsonl")) {
                    continue;
                }
                let path = e.path();
                let Ok(st) = std::fs::metadata(&path) else { continue };
                let mtime = st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9;
                if now - mtime >= age_cap {
                    continue;
                }
                let stamp = fleetd_infra::filecache::FileStamp::from_meta(&st);
                kept.insert(path.clone());
                let died = match self.seen.get(&path) {
                    Some(held) if held.stamp == stamp => held.died,
                    prev => {
                        let Ok(seen) = read_lane_death(&path, stamp, prev, k) else {
                            return (None, Vec::new());
                        };
                        let died = seen.died;
                        self.seen.insert(path, seen);
                        died
                    }
                };
                deaths.extend(died.map(|(at, _)| at));
            }
        }
        self.seen.retain(|p, _| !p.starts_with(&base) || kept.contains(p));
        (Some(running), deaths)
    }
}

fn read_lane_death(
    path: &Path,
    stamp: fleetd_infra::filecache::FileStamp,
    prev: Option<&SeenLane>,
    k: &Knobs,
) -> std::io::Result<SeenLane> {
    use fleetd_infra::filecache::{AppendProbe, FileStamp};
    let real = std::fs::canonicalize(path)?;
    let mut file = fleetd_infra::fs::open_no_follow(&real, std::fs::OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let post_stamp = FileStamp::from_meta(&meta);
    let len = post_stamp.len;

    let begin = len.saturating_sub(k.tail_bytes);
    // A cold scan skips the line touching a nonzero cut, even at a line boundary.
    let visible = |offset| begin == 0 || offset > begin;
    let append = prev.and_then(|held| {
        let probe = held.probe.as_ref()?;
        (visible(probe.read_to) && probe.prefix_matches(&mut file, post_stamp))
            .then_some((probe.read_to, held.died.filter(|&(_, start)| visible(start))))
    });
    let (start, previous) = append.unwrap_or((begin, None));
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    (&mut file).take(len - start).read_to_end(&mut bytes)?;
    let died = death_verdict(&bytes, start, &k.death_marks).unwrap_or(previous)
        .filter(|&(_, offset)| visible(offset));
    // A partial last row can change its verdict when completed. Never carry it forward as settled.
    let probe = if bytes.last() == Some(&b'\n') && bytes.len() as u64 == len - start {
        AppendProbe::capture(&mut file, post_stamp, len).ok()
    } else {
        None
    };
    Ok(SeenLane { stamp, probe, died })
}

/// The newest assistant or user record supersedes any previous verdict. Count bytes, not
/// decoded characters, to keep the record's offset comparable with the next tail cut.
fn death_verdict(bytes: &[u8], start: u64, marks: &[String]) -> Option<Option<(f64, u64)>> {
    let mut offset = start + bytes.len() as u64;
    let (last, offset) = bytes.rsplit(|&b| b == b'\n').find_map(|line| {
        let at = offset - line.len() as u64;
        offset = at.saturating_sub(1);
        let row = fleetd_infra::json::decode::<Value>(String::from_utf8_lossy(line).as_bytes()).ok()?;
        matches!(row.get("type").and_then(Value::as_str), Some("assistant" | "user")).then_some((row, at))
    })?;
    if last["type"] != "assistant" || !truthy(last.get("isApiErrorMessage")) {
        return Some(None);
    }
    let content = &last["message"]["content"];
    let text = match content {
        Value::Array(blocks) => blocks.iter().filter(|b| b.is_object()).map(|b| py_str(&b["text"])).collect::<Vec<_>>().join(" "),
        other => py_str(other),
    };
    if !marks.iter().any(|m| text.contains(m.as_str())) {
        return Some(None);
    }
    Some(last.get("timestamp").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc)
        .map(|ts| (ts.as_unix_f64(), offset)))
}

/// What a round reads besides the shelf: the register's records by seat, or why the register did not read.
pub type Records = Result<BTreeMap<String, Value>, String>;

/// The resident's plan-pace state: the shelf's cursors and rows, and the kept targets.
#[derive(Default)]
pub struct Pace {
    shelf: Shelf,
    targets: Targets,
    lanes: Lanes,
}

#[derive(Clone, Debug)]
pub struct Reading {
    pub held: Value,
    pub records: BTreeMap<String, Value>,
    pub next_expiry: Option<f64>,
}

impl Reading {
    pub fn unread(at: f64, why: String) -> Reading {
        Reading { held: json!({"at": at, "error": why, "keys": {}, "provider": null}), records: BTreeMap::new(), next_expiry: None }
    }
}

impl Pace {
    /// A new reading at `now`: read what was appended, judge each key's families.
    pub fn refresh(&mut self, now: f64, k: &Knobs, records: &Records, census: &Census) -> Reading {
        let window = k.window_s;
        let mut held = json!({"at": now, "error": null, "keys": {}, "provider": null});
        if let Err(why) = self.shelf.refresh(now, window, k) {
            return Reading::unread(now, format!("usage shelf unreadable ({why})"));
        }
        let members = match records {
            Ok(m) => m,
            Err(why) => return Reading::unread(now, format!("seat membership unreadable ({why})")),
        };
        let limits = match read_card(&k.limits_file, k.record_max_bytes) {
            Ok(limits) => limits.unwrap_or_default(),
            Err(why) => return Reading::unread(now, format!("limits record unreadable ({why})")),
        };
        let mut targets = match self.targets.load(&k.state_file, k.record_max_bytes) {
            Ok(targets) => targets.clone(),
            Err(why) => return Reading::unread(now, format!("kept targets unreadable ({why})")),
        };
        held["provider"] = json!(limits.provider);
        let keys = keys_of(self.shelf.seats.iter().chain(members.keys()), members, k);
        let mut moved = false;
        for (label, seats) in &keys {
            let Value::Object(kept) = targets.entry(label.clone()).or_insert_with(|| json!({})) else {
                return Reading::unread(now, format!("kept targets unreadable ({} holds no object for {label})", k.state_file.display()));
            };
            let mut judging = Judging { lanes: &mut self.lanes, census, kept, moved: &mut moved };
            held["keys"][label] = judge(&self.shelf, label, seats, &limits, now, k, &mut judging);
        }
        if moved {
            self.targets.save(&k.state_file, targets);
        } else {
            self.targets.hold(targets);
        }
        Reading { next_expiry: self.next_expiry(&held, now, k), held, records: members.clone() }
    }

    /// The next instant the reading moves with no input moving: a row leaves the window, or a key's or a family's newest
    /// row turns stale (each its own: one key going quiet while another draws is a staleness of its own); no sooner than
    /// `planpace.refresh_s` after this round. None when the shelf holds no row (at rest).
    fn next_expiry(&self, held: &Value, now: f64, k: &Knobs) -> Option<f64> {
        if self.shelf.more {
            return Some(now + k.refresh_s);
        }
        let leaves = self.shelf.rows.iter().map(|r| r.at + k.window_s);
        let keys = held["keys"].as_object().into_iter().flat_map(Map::values);
        let newest = keys.flat_map(|got| {
            let families = got["families"].as_object().into_iter().flat_map(Map::values).map(|f| &f["tokens"]["newest"]);
            std::iter::once(&got["newest"]).chain(families).filter_map(Value::as_f64).collect::<Vec<_>>()
        });
        leaves
            .chain(newest.map(|n| n + k.max_age_s))
            .filter(|t| *t > now)
            .reduce(f64::min)
            .map(|t| t.max(now + k.refresh_s))
    }
}

/// What one key's judgment moves besides its reading: the deaths cache, the census it counts, its kept targets, and
/// whether any target moved (the round then keeps them).
struct Judging<'a> {
    lanes: &'a mut Lanes,
    census: &'a Census,
    kept: &'a mut Map<String, Value>,
    moved: &'a mut bool,
}

fn judge(shelf: &Shelf, label: &str, seats: &BTreeMap<String, Value>, limits: &Limits, now: f64, k: &Knobs,
         j: &mut Judging) -> Value {
    let limits = &limits.of_key(seats);
    let window = k.window_s;
    let ours = |r: &&Row| seats.contains_key(&r.seat);
    let rows: Vec<&Row> = shelf.rows.iter().filter(ours).filter(|r| now - r.at <= window).collect();
    let newest = shelf.rows.iter().filter(ours).map(|r| r.at).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
    let first = ((now - window) / 60.0).floor() as i64 + 1;
    let last = newest.map_or(-1, |n| (n / 60.0).floor() as i64 - 1);
    let fresh_key = newest.is_some_and(|n| now - n <= k.max_age_s);
    let key_total = if last >= first { key_minutes(&rows, first, last, limits.key) } else { None };
    let fair = if fresh_key && last >= first { fair_pace(&rows, last, limits.key, k) } else { None };
    let mut seat_family = Map::new();
    for (seat, record) in seats {
        let model = record.get("upstream_model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned).or_else(|| {
            shelf.rows.iter().filter(|r| &r.seat == seat).max_by(|a, b| a.at.total_cmp(&b.at)).map(|r| r.model.clone())
        });
        let family = model.filter(|m| !m.is_empty()).map(|m| model_family(&m, &limits.known));
        seat_family.insert(seat.clone(), json!(family));
    }
    struct Fam<'a> {
        calls: u64,
        errors: u64,
        named: Map<String, Value>,
        rows: Vec<&'a Row>,
        error_minutes: BTreeSet<i64>,
    }
    let blank = || Fam { calls: 0, errors: 0, named: Map::new(), rows: Vec::new(), error_minutes: BTreeSet::new() };
    let mut by_family: BTreeMap<String, Fam> = BTreeMap::new();
    for r in &rows {
        let e = by_family.entry(model_family(&r.model, &limits.known)).or_insert_with(blank);
        e.calls += 1;
        e.rows.push(r);
        if r.refused {
            e.errors += 1;
            // An overload minute is not a limit our traffic passed: it never holds width.
            if !r.overload {
                e.error_minutes.insert(r.minute());
            }
            let name = r.named.clone().unwrap_or_default();
            let n = e.named.get(&name).and_then(Value::as_u64).unwrap_or(0);
            e.named.insert(name, json!(n + 1));
        }
    }
    for fam in seat_family.values().filter_map(Value::as_str) {
        by_family.entry(fam.to_owned()).or_insert_with(blank);
    }
    let mut families = Map::new();
    for (family, e) in &by_family {
        let family_newest = shelf
            .rows
            .iter()
            .filter(ours)
            .filter(|r| &model_family(&r.model, &limits.known) == family)
            .map(|r| r.at)
            .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
        let tokens = json!({
            "axes": token_minutes(&e.rows, first, last, limits.axes.get(family)),
            "minutes": (last - first + 1).max(0), "newest": family_newest,
            "fresh": family_newest.is_some_and(|n| now - n <= k.max_age_s),
        });
        // A key member without family custody could be this family's: usage aging out never makes that exact room.
        let mut missing: Vec<String> = seats.keys().filter(|s| seat_family[*s].is_null()).cloned().collect();
        let (mut builders, mut deaths, mut counted) = (0i64, 0u64, 0u32);
        for seat in seats.keys().filter(|s| seat_family[*s].as_str() == Some(family)) {
            let memo = j.census.fresh(seat, now, k);
            let (count, died) = j.lanes.read(memo.as_ref().and_then(|m| m.running), memo.as_ref().and_then(|m| m.transcript.as_deref()), now, k);
            // Only the process census proves absence: an expired memo on a live or unproven seat stays UNKNOWN.
            let count = count.or_else(|| j.census.stopped.contains(seat).then_some(0));
            match count {
                Some(n) => {
                    builders = builders.saturating_add(n);
                    counted += 1; // a fresh zero is evidence; solely missing memos are not
                }
                None => missing.push(seat.clone()),
            }
            deaths += died.iter().filter(|at| now - **at <= window).count() as u64;
        }
        let builders = (counted > 0).then_some(builders);
        let share = (e.calls > 0).then(|| e.errors as f64 / e.calls as f64);
        let base = json!({"calls": e.calls, "errors": e.errors, "named": e.named, "error_minutes": e.error_minutes.len(),
                          "share": share, "deaths": deaths, "census_missing": missing, "tokens": tokens});
        let kept = j.kept.get(family).filter(|s| s.get("target").is_some_and(Value::is_i64)).cloned();
        if kept.is_none() && builders.is_none() {
            j.kept.remove(family);
            families.insert(family.clone(), merge(base, json!({"builders": null, "target": null, "changed_at": null,
                                                                "why": NO_SEAT_CENSUS, "census_unknown": true,
                                                                "measured_decision": false})));
            continue;
        }
        let mut state = match kept {
            Some(state) => state,
            None => {
                let start = json!({"target": builders.unwrap_or_default() + k.step_up, "changed_at": now, "why": "start"});
                j.kept.insert(family.clone(), start.clone());
                *j.moved = true;
                start
            }
        };
        let judged = json!({"calls": e.calls, "errors": e.errors, "deaths": deaths});
        // A lower bound freezes movement: a remembered target is display only until the next complete decision.
        let measured = measured_tokens(&tokens) && builders.is_some() && missing.is_empty();
        let mut why = None;
        if measured {
            (state, why) = step(state, &judged, builders, now, &tokens, Some(last), k);
        } else if builders.is_some() && (e.errors > 0 || deaths > 0) {
            state["why"] = json!(format!("observed errors; burst versus pressure not judged: {:.1}% 429s, {deaths} deaths",
                                         100.0 * share.unwrap_or(0.0)));
        }
        if why.is_some() {
            j.kept.insert(family.clone(), state.clone());
            *j.moved = true;
        }
        let mut said = state.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("start").to_owned();
        if significant(&judged, k) && !error_pressure(&judged, &tokens, k) && !said.starts_with("burst below token pressure line:") {
            said = format!("burst below token pressure line: {said}");
        }
        let entry = merge(base, json!({"builders": builders, "target": state["target"], "changed_at": state.get("changed_at"),
                                       "why": said, "census_unknown": builders.is_none(), "measured_decision": measured}));
        families.insert(family.clone(), entry);
    }
    json!({"key": label, "seats": seats.keys().collect::<Vec<_>>(), "families": families, "newest": newest,
           "seat_family": seat_family, "key_total": key_total, "fair": fair})
}

fn merge(mut a: Value, b: Value) -> Value {
    if let (Some(a), Value::Object(b)) = (a.as_object_mut(), b) {
        a.extend(b);
    }
    a
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

fn significant(judged: &Value, k: &Knobs) -> bool {
    let calls = f(&judged["calls"]);
    let share = if calls != 0.0 { f(&judged["errors"]) / calls } else { 0.0 };
    calls >= k.min_calls && (share > k.share_hold || truthy(judged.get("deaths")))
}

/// Whether either known axis reaches `share` of its own configured limit.
fn pressure_at(tokens: &Value, share: f64) -> bool {
    tokens["axes"].as_object().is_some_and(|axes| {
        axes.values().any(|a| {
            let limit = f(&a["limit"]);
            limit != 0.0 && !a["max"].is_null() && f(&a["max"]) >= limit * share
        })
    })
}

/// 429 pressure, not a burst: enough family calls to judge AND the family's own token pressure.
pub fn error_pressure(judged: &Value, tokens: &Value, k: &Knobs) -> bool {
    significant(judged, k) && pressure_at(tokens, k.cut_share)
}

fn measured_tokens(tokens: &Value) -> bool {
    truthy(tokens.get("fresh"))
        && truthy(tokens.get("minutes"))
        && AXES.iter().all(|(a, _, _)| truthy(tokens["axes"][a].get("limit")) && !tokens["axes"][a]["max"].is_null())
}

fn step(state: Value, judged: &Value, builders: Option<i64>, now: f64, tokens: &Value, completed: Option<i64>, k: &Knobs)
        -> (Value, Option<String>) {
    let with = |mut s: Value, fields: Value| {
        if let (Some(s), Value::Object(f)) = (s.as_object_mut(), fields) {
            s.extend(f);
        }
        s
    };
    let target = state["target"].as_i64().unwrap_or_default();
    let initial = state["why"] == "start";
    if !initial && now - f(&state["changed_at"]) < k.step_s {
        return (state, None);
    }
    let calls = f(&judged["calls"]);
    if calls < k.min_calls {
        return (state, None); // too few calls in the complete window for a decision
    }
    let share = f(&judged["errors"]) / calls;
    let deaths = f(&judged["deaths"]);
    let mut binding: Option<(&str, f64)> = None;
    for (axis, a) in tokens["axes"].as_object().into_iter().flatten() {
        let limit = f(&a["limit"]);
        if limit == 0.0 {
            continue;
        }
        let ratio = if a["max"].is_null() { -1.0 } else { f(&a["max"]) / limit };
        if binding.is_none_or(|(_, best)| ratio > best) {
            binding = Some((a["axis"].as_str().unwrap_or(axis), ratio));
        }
    }
    let fraction = binding.map_or(0.0, |(_, r)| r);
    let named = binding.and_then(|(axis, _)| AXES.iter().find(|(a, _, _)| *a == axis)).map_or("token", |(_, _, l)| *l);
    let said = format!("{:.1}% 429s on {} calls, {} deaths; max {:.1}% of the model's {named} limit", 100.0 * share, calls as i64,
                       deaths as i64, 100.0 * fraction);
    let burst = significant(judged, k);
    let Some(builders) = builders else {
        return (with(state, json!({"why": format!("builder census UNKNOWN; no headroom move: {said}")})), None);
    };
    let pressed = error_pressure(judged, tokens, k);
    let (new, why) = if pressed {
        let base = target.min(builders);
        (0.max((target - 1).min((base as f64 * k.target_cut) as i64)), format!("cut: {said}"))
    } else if !pressure_at(tokens, k.raise_share) {
        let raised = state.get("raised_through").and_then(Value::as_i64).unwrap_or(-1);
        if !completed.is_some_and(|m| m > raised) {
            let why = format!("holding completed-minute headroom: {said}");
            return (with(state, json!({"why": why})), Some(why));
        }
        (k.target_max.min(target + k.step_up), format!("raised on token headroom: {said}"))
    } else if pressure_at(tokens, k.cut_share) {
        (target, format!("holding near token limit: {said}"))
    } else {
        (target, format!("holding measured token headroom: {said}"))
    };
    if burst && !pressed {
        let why = format!("burst below token pressure line: {why}");
        return (with(state, json!({"why": why})), Some(why));
    }
    if new == target {
        // A capped raise still consumes its completed minute, or the next read repeats the capped step.
        return match completed.filter(|_| why.starts_with("raised on token headroom:")) {
            Some(m) => (with(state, json!({"why": why, "raised_through": m})), Some(why)),
            None => (with(state, json!({"why": why})), None),
        };
    }
    let mut moved = with(state, json!({"target": new, "changed_at": now, "why": why}));
    if let Some(m) = completed {
        moved["raised_through"] = json!(m);
    }
    (moved, Some(why))
}

pub fn pace(held: &Value, seat: &str, now: f64, k: &Knobs) -> Value {
    let Some(at) = held["at"].as_f64() else { return Value::Null };
    if truthy(held.get("error")) || now - at > k.max_age_s {
        return Value::Null;
    }
    for got in held["keys"].as_object().into_iter().flat_map(Map::values) {
        // A key whose newest row has turned stale since the round paces nobody, whatever the held share says.
        if got["newest"].as_f64().is_none_or(|n| now - n > k.max_age_s) {
            continue;
        }
        let fair = &got["fair"];
        let entry = &fair["seats"][seat];
        if truthy(fair.get("pressed")) && entry.is_object() && truthy(entry.get("paced")) {
            return merge(entry.clone(), json!({"key": got["key"], "limit": fair["limit"], "key_rate": fair["key_rate"],
                                                "minutes": fair["minutes"],
                                                "demanding": fair["seats"].as_object().map_or(0, Map::len)}));
        }
    }
    Value::Null
}

pub fn reading(r: &Reading, seat: &str, now: f64, k: &Knobs) -> Value {
    let window = k.window_s;
    let mut out = json!({"at": now, "seat": seat, "key": null, "family": null, "window_s": window, "families": {},
                         "tokens": {}, "covered": true, "why": null, "hold": null, "at_target": null, "key_total": null,
                         "seats": []});
    let held = &r.held;
    if truthy(held.get("error")) {
        out["why"] = held["error"].clone();
        return out;
    }
    let record = r.records.get(seat);
    let provider = held["provider"].as_str();
    let covered = record.and_then(|rec| rec.get("provider")).and_then(Value::as_str).is_some_and(|p| Some(p) == provider);
    let label = key_of(record, &k.key_fields).map_or_else(|| seat.to_owned(), |v| v.join("/"));
    let got = &held["keys"][&label];
    if !got.is_object() || !got["seats"].as_array().is_some_and(|s| s.iter().any(|v| v == seat)) {
        out["covered"] = json!(covered);
        out["why"] = json!("no usage rows for this seat in the current window; planpace.max_age_s freshness is UNKNOWN");
        return out;
    }
    out["key"] = json!(label);
    out["families"] = got["families"].clone();
    out["family"] = got["seat_family"][seat].clone();
    out["key_total"] = got["key_total"].clone();
    out["seats"] = got["seats"].clone();
    let family = py_str(&out["family"]);
    let entry = out["families"].get(out["family"].as_str().unwrap_or_default()).cloned().unwrap_or_else(|| json!({"calls": 0, "tokens": {}}));
    let tok = if truthy(entry.get("tokens")) { entry["tokens"].clone() } else { json!({}) };
    out["tokens"] = tok.clone();
    let max_age = k.max_age_s;
    let Some(newest) = tok["newest"].as_f64() else {
        out["covered"] = json!(covered);
        out["why"] = json!(format!("{} has no usage row in the last {:.0}s (planpace.max_age_s {:.0}), so its error share is not measured",
                                   py_none(&out["family"], &family), window, max_age));
        return out;
    };
    // Fresh at the round, and still fresh now: a family that went quiet since reads stale, never its old share.
    if !truthy(tok.get("fresh")) || now - newest > max_age {
        out["why"] = json!(format!("the family's newest usage row is {:.0}s old (planpace.max_age_s {max_age:.0}), so its error share is not measured",
                                   now - newest));
        return out;
    }
    if !truthy(tok.get("minutes")) || AXES.iter().any(|(a, _, _)| tok["axes"][a]["max"].is_null()) {
        out["why"] = json!(format!("{} has no whole minute of token rows in the last {window:.0}s, so its pressure is not measured", family));
        return out;
    }
    let missing: Vec<&str> = AXES.iter().filter(|(a, _, _)| !truthy(tok["axes"][a].get("limit"))).map(|(_, field, _)| *field).collect();
    if !missing.is_empty() {
        out["why"] = json!(format!("{family}'s provider limits are unknown for {}; pressure and target movement are UNKNOWN", missing.join(", ")));
        return out;
    }
    let calls = f(&entry["calls"]);
    if calls < k.min_calls {
        out["why"] = json!(format!("{family} made {} calls in the last {window:.0}s, under planpace.error_min_calls {:.0}, so its error share is not measured",
                                   calls as i64, k.min_calls));
        return out;
    }
    if truthy(entry.get("census_unknown")) {
        out["why"] = json!("fresh seatlive live-builder census is UNKNOWN; no target step or at-target ceiling hold");
        return out;
    }
    if truthy(entry.get("measured_decision")) && error_pressure(&entry, &tok, k) {
        out["hold"] = entry;
    } else if truthy(entry.get("measured_decision")) && !entry["builders"].is_null() && f(&entry["builders"]) >= f(&entry["target"]) {
        out["at_target"] = entry;
    }
    out
}

/// `"%s" % value` for a family name that may be None.
fn py_none(v: &Value, text: &str) -> String {
    if v.is_null() { "None".into() } else { text.to_owned() }
}

/// `"%s" % value` for a count or a None.
fn py_text(v: Option<&Value>, absent: &str) -> String {
    match v {
        None => absent.to_owned(),
        Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Builders, target, calls, 429s and share per family in the window, for a person: one clause per family.
pub fn summary(reading: &Value) -> String {
    let parts: Vec<String> = reading["families"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(family, e)| {
            let share = e["share"].as_f64().map_or_else(|| "n/a".to_owned(), |s| format!("{:.1}%", 100.0 * s));
            let builders = if e["builders"].is_null() { "?".to_owned() } else { py_text(e.get("builders"), "?") };
            format!("{family} {builders}/{} builders, {} 429s on {} calls ({share}), {} deaths",
                    py_text(e.get("target"), "?"), f(&e["errors"]) as i64, f(&e["calls"]) as i64, f(&e["deaths"]) as i64)
        })
        .collect();
    if parts.is_empty() { "no calls".into() } else { parts.join("; ") }
}

fn label(axis: &str) -> &'static str {
    AXES.iter().find(|(a, _, _)| *a == axis).map_or("token", |(_, _, l)| l)
}

pub fn tokens(reading: &Value) -> String {
    reading["tokens"]["axes"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(axis, _)| AXES.iter().any(|(a, _, _)| a == axis))
        .map(|(axis, d)| {
            let m = |v: &Value| v.as_f64().map_or_else(|| "UNKNOWN".to_owned(), |x| format!("{:.1}M", x / 1e6));
            let of = if truthy(d.get("limit")) { format!(" of {:.1}M", f(&d["limit"]) / 1e6) } else { String::new() };
            format!("; {}/min median {}, max {}{of}", label(axis), m(&d["median"]), m(&d["max"]))
        })
        .collect()
}

fn key_text(total: &Value) -> String {
    if !truthy(Some(total)) || total["max"].is_null() {
        return "key all-model tokens/min (cached included): UNKNOWN (no row in the window carries the collector's in_total)".into();
    }
    let limit = if truthy(total.get("limit")) {
        format!("{:.1}M", f(&total["limit"]) / 1e6)
    } else {
        format!("UNKNOWN (limits.per_minute names no {KEY_LIMIT_FIELD})")
    };
    format!("key all-model tokens/min (cached included): median {:.1}M, max {:.1}M of {limit} over {} whole minutes; never a \
             target input, the fair-share pace's only input", f(&total["median"]) / 1e6, f(&total["max"]) / 1e6, f(&total["minutes"]) as i64)
}

fn local_hhmm(at: f64) -> String {
    let t = at.floor() as i64;
    let local = (t + fleetd_infra::time::Zone::local().offset_at(t)).rem_euclid(86_400);
    format!("{:02}:{:02}", local / 3600, local % 3600 / 60)
}

pub fn readout(held: &Value, args: &[String], now: f64, k: &Knobs) -> Vec<String> {
    let window = k.window_s;
    if truthy(held.get("error")) {
        return vec![format!("planpace UNKNOWN: {}", py_str(&held["error"]))];
    }
    let only = args.iter().position(|a| a == "--seat").and_then(|i| args.get(i + 1));
    let mut lines = Vec::new();
    let mut keys: Vec<(&String, &Value)> = held["keys"].as_object().into_iter().flatten().collect();
    keys.sort_by(|a, b| a.0.cmp(b.0));
    for (label, got) in keys {
        let seats: Vec<&str> = got["seats"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if only.is_some_and(|s| !seats.contains(&s.as_str())) {
            continue;
        }
        lines.push(format!("{label} ({} seats); provider rate limits are per model, not pooled", seats.len()));
        lines.push(format!("  {}", key_text(&got["key_total"])));
        let fair = &got["fair"];
        if truthy(Some(fair)) {
            let minutes = f(&fair["minutes"]) as i64;
            let mut by: Vec<(&String, &Value)> = fair["seats"].as_object().into_iter().flatten().collect();
            by.sort_by(|a, b| f(&b.1["rate"]).total_cmp(&f(&a.1["rate"])));
            let each: Vec<String> = by
                .iter()
                .map(|(name, e)| {
                    let paced = if truthy(e.get("paced")) { format!(" PACED {:.1}s", f(&e["delay_s"])) } else { String::new() };
                    format!("{name} {:.1}M of {:.1}M{paced}", f(&e["rate"]) / 1e6, f(&e["share"]) / 1e6)
                })
                .collect();
            lines.push(format!("  fair share over {minutes} whole minute{}, key {:.1}M/min of {:.1}M ({}): {}",
                               if minutes != 1 { "s" } else { "" }, f(&fair["key_rate"]) / 1e6, f(&fair["limit"]) / 1e6,
                               if truthy(fair.get("pressed")) { "pressed" } else { "under planpace.headroom_cut_share, nobody paced" },
                               each.join("; ")));
        }
        let mut families: Vec<(&String, &Value)> = got["families"].as_object().into_iter().flatten().collect();
        families.sort_by(|a, b| a.0.cmp(b.0));
        for (family, entry) in families {
            let tokens = &entry["tokens"];
            for (axis, _, axis_label) in AXES {
                let data = &tokens["axes"][axis];
                let measured = if data["median"].is_null() {
                    "UNKNOWN (no whole minute in the window)".to_owned()
                } else {
                    let limit = if truthy(data.get("limit")) { format!("{:.3}M", f(&data["limit"]) / 1e6) } else { "UNKNOWN".into() };
                    format!("median {:.3}M, max {:.3}M of {limit} over {} whole minutes", f(&data["median"]) / 1e6,
                            f(&data["max"]) / 1e6, f(&tokens["minutes"]) as i64)
                };
                let age = tokens["newest"].as_f64().map_or_else(|| "?".to_owned(), |n| ((now - n) as i64).to_string());
                let stale = if truthy(tokens.get("fresh")) { "" } else { " (STALE)" };
                lines.push(format!("  {family} {axis_label}/min: {measured}; newest family row {age}s old{stale}"));
            }
            let calls = f(&entry["calls"]);
            let share = if calls < k.min_calls {
                format!("UNKNOWN ({} calls, under planpace.error_min_calls)", calls as i64)
            } else {
                format!("{:.1}% ({} on {} calls)", 100.0 * f(&entry["share"]), f(&entry["errors"]) as i64, calls as i64)
            };
            let unknown = entry["builders"].is_null();
            let missing = entry["census_missing"].as_array().map_or(0, Vec::len);
            let builders = if unknown {
                "UNKNOWN".to_owned()
            } else if missing > 0 {
                format!("{} known + {missing} UNKNOWN", f(&entry["builders"]) as i64)
            } else {
                (f(&entry["builders"]) as i64).to_string()
            };
            let target = if unknown { "UNKNOWN".to_owned() } else { py_text(entry.get("target"), "None") };
            let changed = entry["changed_at"].as_f64().filter(|c| *c != 0.0).map_or_else(|| "?".to_owned(), local_hhmm);
            let why = entry["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("start");
            lines.push(format!("  {family}: builders {builders}, target {target} ({why} {changed}), 429 share {share}, deaths {}, last {window:.0}s",
                               f(&entry["deaths"]) as i64));
        }
    }
    if lines.is_empty() {
        lines.push(format!("planpace: no usage rows in the window{}", only.map_or_else(String::new, |s| format!(" for {s}"))));
    }
    lines
}

pub fn line(reading: &Value, k: &Knobs) -> Value {
    let entry = &reading["hold"];
    if truthy(Some(entry)) {
        let named = entry["named"]
            .as_object()
            .and_then(|n| n.iter().fold(None, |best: Option<(&String, f64)>, (name, c)| match best {
                Some((_, b)) if b >= f(c) => best,
                _ => Some((name, f(c))),
            }))
            .map_or("unnamed".to_owned(), |(n, _)| n.clone());
        let binding = reading["tokens"]["axes"].as_object().and_then(|axes| {
            axes.values()
                .filter(|a| truthy(a.get("limit")) && !a["max"].is_null() && f(&a["max"]) >= f(&a["limit"]) * k.cut_share)
                .fold(None, |best: Option<&Value>, a| match best {
                    Some(b) if f(&b["max"]) / f(&b["limit"]) >= f(&a["max"]) / f(&a["limit"]) => best,
                    _ => Some(a),
                })
        });
        let measure = binding.map_or_else(
            || "measured model pressure".to_owned(),
            |a| format!("{} max {:.1}% of its own limit", label(a["axis"].as_str().unwrap_or_default()), 100.0 * f(&a["max"]) / f(&a["limit"])),
        );
        return json!(format!(
            "[fleet plan-pace] {}'s errors coincide with token-limit pressure: {} 429s on {} calls ({:.1}%) in the last {:.0}s, \
             over planpace.error_share_hold {:.1}%; {measure} over planpace.headroom_cut_share {:.0}%; the vendor named {named} most. \
             Hold this new builder until a builder ends or pressure falls.",
            py_text(reading.get("family"), "None"), f(&entry["errors"]) as i64, f(&entry["calls"]) as i64, 100.0 * f(&entry["share"]),
            f(&reading["window_s"]), 100.0 * k.share_hold, 100.0 * k.cut_share));
    }
    let entry = &reading["at_target"];
    if truthy(Some(entry)) {
        let why = entry["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("start");
        return json!(format!(
            "[fleet plan-pace] {} on {} is at its computed lane ceiling: {} builders running, target {} ({why}); last {:.0}s: \
             {:.1}% 429s on {} calls, {} deaths{}. Hold this new builder: start it when a running one ends; headroom raises the \
             target on each planpace.target_step_s, whether or not the old target was reached (`fleet q planpace`).",
            py_text(reading.get("family"), "None"), py_text(reading.get("key"), "None"), f(&entry["builders"]) as i64,
            f(&entry["target"]) as i64, f(&reading["window_s"]), 100.0 * f(&entry["share"]), f(&entry["calls"]) as i64,
            f(&entry["deaths"]) as i64, tokens(reading)));
    }
    Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limits_record_or_kept_targets_that_do_not_read_are_the_readings_error() {
        let base = std::env::var_os("FRONT_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("g5pace-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let k = Knobs::of(&root, &Settings::empty());
        let records: Records = Ok(BTreeMap::new());
        let error = |state: &mut Pace| state.refresh(1_796_400_000.0, &k, &records, &Census { dir: root.join("no-memos"), max_bytes: 0, stopped: BTreeSet::new() }).held["error"].clone();
        // Each write a new inode, as the controller's replace makes one: the targets are re-read by their stamp.
        let replace = |path: &Path, body: &[u8]| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, body).unwrap();
            std::fs::rename(tmp, path).unwrap();
        };
        let mut state = Pace::default();
        assert_eq!(error(&mut state), Value::Null, "absent: no limits, no targets");
        replace(&k.state_file, br#"{"key": {"f": {"target": 2}}}"#);
        assert_eq!(error(&mut state), Value::Null);
        replace(&k.state_file, b"{\"key\": ");
        let said = error(&mut state);
        assert!(said.as_str().is_some_and(|w| w.starts_with("kept targets unreadable")), "{said}");
        std::fs::remove_file(&k.state_file).unwrap();
        replace(&k.limits_file, b"{\"limits\": ");
        let said = error(&mut state);
        assert!(said.as_str().is_some_and(|w| w.starts_with("limits record unreadable")), "{said}");
        assert!(card_families(&k.limits_file, k.record_max_bytes).is_err(), "a card that is there and does not read");
        assert_eq!(card_families(&root.join("none.json"), k.record_max_bytes), Ok(None), "no card");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// capacity.py slots_memo_state: `doc.get("v") == SLOTS_MEMO_VERSION`, Python's equality, so 1.0 and true are version 1.
    #[test]
    fn a_memo_whose_version_is_a_float_one_is_fresh() {
        let root = std::env::temp_dir().join(format!("g5pacev1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let k = Knobs::of(&root, &Settings::empty());
        let census = Census { dir: root.clone(), max_bytes: 65536, stopped: BTreeSet::new() };
        for (v, fresh) in [(json!(1.0), true), (json!(true), true), (json!("1"), false)] {
            std::fs::write(memo_path(&root, "s1"), json!({"v": v, "seat": "s1", "at": 990.0, "running": 2}).to_string()).unwrap();
            assert_eq!(census.fresh("s1", 1000.0, &k).is_some(), fresh, "v {v}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The limits record names one provider; a seat on another provider (or on none its record names) is not under it, and a
    /// model name that merely contains one of its families' names lends it nothing.
    #[test]
    fn a_limits_record_binds_only_the_keys_of_the_provider_it_names() {
        let base = std::env::var_os("FRONT_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pace-scope-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&root);
        let k = Knobs::of(&root, &Settings::empty());
        std::fs::create_dir_all(k.limits_file.parent().unwrap()).unwrap();
        std::fs::write(&k.limits_file, json!({"provider": "vendor", "limits": {"per_minute": {
            "total_tokens_all_models_including_cached": 10_000_000,
            "flash": {"uncached_input_tokens": 700_000, "output_tokens": 70_000}}}}).to_string()).unwrap();
        std::fs::create_dir_all(&k.usage_dir).unwrap();
        // A whole minute: both seats draw 12M a minute on a model whose name holds the word "flash".
        let now: f64 = 1_796_400_120.0;
        let rows: String = ["own", "other", "unnamed"].iter().flat_map(|seat| [90.0, 30.0].map(|ago| {
            let (day, s) = (((now - ago) / 86400.0).floor() as i64, (now - ago).rem_euclid(86400.0) as i64);
            let (y, m, d) = fleetd_infra::time::civil_from_days(day);
            json!({"timestamp": format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60), "seat": seat,
                   "model": "any-flash", "status": 200, "in_total": 24_000_000, "in_uncached": 900_000, "out_total": 1000,
                   "latency_ms": 2000}).to_string() + "\n"
        })).collect();
        let (y, m, d) = fleetd_infra::time::civil_from_days((now / 86400.0).floor() as i64);
        std::fs::write(k.usage_dir.join(format!("{y:04}-{m:02}-{d:02}.jsonl")), rows).unwrap();
        let record = |provider: &str| json!({"provider": provider, "plan": "p"});
        let records: Records = Ok(BTreeMap::from([("own".to_owned(), record("vendor")), ("other".to_owned(), record("elsewhere")),
                                                  ("unnamed".to_owned(), json!({}))]));
        let census = Census { dir: root.join("no-memos"), max_bytes: 0, stopped: BTreeSet::new() };
        let held = Pace::default().refresh(now, &k, &records, &census).held;
        assert_eq!(held["error"], Value::Null, "{held}");
        assert!(pace(&held, "own", now, &k).is_object(), "the provider's own key is over its limit: {held}");
        for (key, seat) in [("elsewhere/p", "other"), ("unnamed", "unnamed")] {
            assert!(pace(&held, seat, now, &k).is_null(), "{seat} is paced by a limit that is not its key's: {held}");
            let axis = &held["keys"][key]["families"]["flash"]["tokens"]["axes"]["in_uncached"];
            assert!(axis["max"].is_number() && axis["limit"].is_null(), "{seat}: {axis}");
        }
        assert_eq!(seat_shares(&held, now, &k).keys().collect::<Vec<_>>(), ["own"], "no lane reading for the other two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_429_names_its_limit_and_an_overload_is_not_one() {
        let total = r#"{"detail":"Rate limit exceeded. Please slow down your requests. Limit: 10000000 tokens/minute."}"#;
        let model = r#"{"detail":"Limit: 24290 uncached input tokens/minute."}"#;
        assert_eq!(named(total), "tokens/minute");
        assert_eq!(named(model), "uncached input tokens/minute");
        assert_eq!(named("Service temporarily overloaded"), "overloaded");
        assert_eq!(named(""), "unnamed");
        assert!(overload("Service temporarily overloaded") && !overload(total) && !overload(model));
    }

    #[test]
    fn a_key_that_went_quiet_paces_nobody_and_its_staleness_is_its_own_expiry() {
        let k = Knobs::of(Path::new("/r"), &Settings::empty());
        let fair = json!({"pressed": true, "limit": 10.0, "key_rate": 12.0, "minutes": 2,
                          "seats": {"s": {"rate": 12.0, "share": 5.0, "paced": true, "delay_s": 1.0}}});
        let tokens = |n: f64| json!({"newest": n});
        let held = json!({"at": 1000.0, "error": null, "keys": {
            "quiet": {"key": "quiet", "newest": 100.0, "fair": fair, "families": {"f": {"tokens": tokens(100.0)}}},
            "busy": {"key": "busy", "newest": 900.0, "fair": null, "families": {"g": {"tokens": tokens(900.0)}}}}});
        assert!(pace(&held, "s", 350.0, &k).is_object(), "fresh at 350: paced");
        assert!(pace(&held, "s", 401.0, &k).is_null(), "the quiet key's newest row is past max_age_s at 401");
        let at = Pace::default().next_expiry(&held, 300.0, &k);
        assert_eq!(at, Some(400.0), "the quiet key turns stale at 100 + 300, before the busy one");
    }

    #[test]
    fn a_refused_seat_wants_an_equal_split_and_only_a_pressed_key_paces() {
        let k = Knobs::of(Path::new("/r"), &Settings::empty());
        let row = |seat: &str, at: f64, all: i64, refused: bool| Row {
            at, seat: seat.into(), model: "m".into(), refused, uncached: 0, output: 0, all: Some(all), named: None,
            latency_ms: (!refused).then_some(2000.0), overload: false,
        };
        let rows = [row("big", 60.0, 18_000_000, false), row("small", 61.0, 0, true), row("big", 120.0, 1_000_000, false)];
        let refs: Vec<&Row> = rows.iter().collect();
        let got = fair_pace(&refs, 2, Some(10_000_000.0), &k).unwrap();
        assert_eq!(got["key_rate"], json!(9_500_000.0), "{got}");
        assert_eq!(got["seats"]["small"]["share"], json!(5_000_000.0));
        assert_eq!(got["seats"]["big"]["paced"], json!(true));
        // (9.5 / 5 - 1) x 2 s
        assert_eq!(got["seats"]["big"]["delay_s"], json!(1.8));
        let calm = fair_pace(&refs, 2, Some(20_000_000.0), &k).unwrap();
        assert_eq!(calm["pressed"], json!(false));
        assert_eq!(calm["seats"]["big"]["delay_s"], json!(0.0));
    }

    #[test]
    fn seat_shares_read_each_seats_family_peak_and_leave_an_unknown_one_out() {
        let k = Knobs::of(Path::new("/r"), &Settings::empty());
        let held = json!({"at": 1000.0, "error": null, "keys": {
            "k1": {"key": "k1", "seat_family": {"a": "fam", "b": "fam", "c": "other", "d": null},
                   "families": {
                       "fam": {"tokens": {"fresh": true, "minutes": 3, "axes": {
                           "input": {"max": 132.0, "limit": 100.0}, "output": {"max": 4.0, "limit": 10.0}}}},
                       "other": {"tokens": {"fresh": false, "minutes": 3, "axes": {"input": {"max": 90.0, "limit": 10.0}}}}}}}});
        let got = seat_shares(&held, 1005.0, &k);
        // The larger axis wins (132 / 100), two seats of one family both read it, and a stale family or a seat with no
        // family is absent -- never a 0 that would look like a measured idle.
        assert_eq!(got, BTreeMap::from([("a".to_string(), 1.32), ("b".to_string(), 1.32)]), "{got:?}");
        assert!(seat_shares(&json!({"at": 1000.0, "error": "busy", "keys": {}}), 1005.0, &k).is_empty());
        assert!(seat_shares(&json!({"at": 1000.0, "error": null, "keys": {}}), 9_000.0, &k).is_empty(), "a reading hours old");
    }

    #[test]
    fn subsequent_delta_reads_are_capped_without_losing_or_duplicating_lines() {
        use std::io::Write;
        let base = std::env::var_os("FRONT_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("g5pace-cap-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut k = Knobs::of(&root, &Settings::empty());
        k.usage_dir = root.join("usage");
        k.first_read_bytes = 512;
        std::fs::create_dir_all(&k.usage_dir).unwrap();
        let now = 1_796_400_300.0;
        let files = day_files(&k.usage_dir, now);
        let path = &files[1];
        let row_line = |i: i64| {
            let ts = UtcTimestamp::from_unix_parts((now - 100.0) as i64 + i, 0).unwrap().format_utc_seconds();
            json!({"timestamp": ts, "seat": format!("seat-{i:02}"), "model": "morph-flash", "status": 200,
                   "in_uncached": i, "out_total": 10, "in_total": 20}).to_string()
        };
        std::fs::write(path, format!("{}\n", row_line(0))).unwrap();
        let mut shelf = Shelf::default();
        shelf.refresh(now, 600.0, &k).unwrap();
        assert_eq!(shelf.rows.len(), 1);
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            for i in 1..=10 {
                writeln!(f, "{}", row_line(i)).unwrap();
            }
        }
        // First refresh after a >first_read_bytes delta must read a bounded chunk, not all 10 rows at once.
        shelf.refresh(now, 600.0, &k).unwrap();
        assert!(
            shelf.rows.len() > 1 && shelf.rows.len() < 11,
            "expected bounded chunk read, got {} rows on first delta refresh",
            shelf.rows.len()
        );
        for _ in 0..8 {
            shelf.refresh(now, 600.0, &k).unwrap();
        }
        let got: Vec<i64> = shelf.rows.iter().map(|r| r.uncached).collect();
        assert_eq!(got, (0..=10).collect::<Vec<_>>(), "all rows must drain in order without loss or duplication");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wave3_take_day_files_and_targets_harden_overflow_and_symlinks() {
        // 1. Signed i64 overflow in take() when in_total + out_total exceeds i64::MAX
        let line = json!({
            "timestamp": "2026-12-07T00:00:00Z",
            "seat": "seat-a",
            "model": "claude-opus",
            "in_total": i64::MAX,
            "out_total": 10,
        })
        .to_string();
        let row = take(line.as_bytes(), &[]).expect("row parses");
        assert_eq!(row.all, Some(i64::MAX));

        // 2. Signed i64 overflow in day_files() on extreme finite or non-finite now
        let dir = std::env::temp_dir().join(format!("g5-pace-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = day_files(&dir, 1e30);
        assert!(day_files(&dir, f64::NAN).is_empty());

        // 3. Targets::load must reject symlinks (both dangling and post-cache swap)
        let dangling = dir.join("dangling.json");
        std::os::unix::fs::symlink(dir.join("missing.json"), &dangling).unwrap();
        let mut t = Targets::default();
        assert!(
            t.load(&dangling, 4096).is_err(),
            "dangling symlink must error, never fail open to empty targets"
        );

        let real = dir.join("real.json");
        let state = dir.join("state.json");
        std::fs::write(&real, "{}\n").unwrap();
        std::fs::write(&state, "{}\n").unwrap();
        let mut cached = Targets::default();
        assert!(cached.load(&state, 4096).is_ok());
        // Replace state.json with a symlink pointing to a file that holds the cached inode
        let saved = dir.join("saved.json");
        std::fs::rename(&state, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &state).unwrap();
        assert!(
            cached.load(&state, 4096).is_err(),
            "symlink substituted after caching must be rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: uncached Census::fresh re-reads every seat's stopguard-slots memo on every planner-resident round
    #[test]
    fn census_fresh_caches_settled_memo_files() {
        let dir = std::env::temp_dir().join(format!("g5-pace-memo-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_800_000_000.0;
        let k = Knobs::of(&dir, &Settings::empty());
        let census = Census { dir: dir.clone(), max_bytes: 1 << 20, stopped: BTreeSet::new() };
        let memo_json = json!({"v": 1, "seat": "seat-a", "at": now - 5.0, "running": 2, "waiting": 0, "helpers": 0, "pad": "m".repeat(16_000)});
        std::fs::write(memo_path(&dir, "seat-a"), memo_json.to_string()).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let warm = census.fresh("seat-a", now, &k).expect("cold memo read");
        assert_eq!(warm.running, Some(2));
        let mark = fleetd_infra::proc::thread_read_mark();
        let sum: i64 = (0..20).filter_map(|_| census.fresh("seat-a", now, &k)?.running).sum();
        assert_eq!(sum, 40);
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
        assert!(delta < 4096, "20 warm Census::fresh calls on settled 16 KiB memo must hit filecache (< 4 KiB), read {delta} B");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: Lanes::read re-reads subagent_cap.tail_bytes (64+ KiB) of every active subagent transcript on
    /// every planner-resident round whenever a single line appends (1.44 MiB/round = 0.13 MiB/s steady live).
    #[test]
    fn lanes_read_appends_incrementally_without_rereading_tail_bytes() {
        use std::io::Write as _;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-pace-lanes-inc-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sess_dir = dir.join("sess-1");
        let sub_dir = sess_dir.join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let main_transcript = dir.join("sess-1.jsonl");
        std::fs::write(&main_transcript, "{}\n").unwrap();
        let sub = sub_dir.join("agent-sub1.jsonl");
        let pad = "a".repeat(1000);
        {
            let mut body = String::new();
            for i in 0..160 {
                body.push_str(&json!({"type": "assistant", "timestamp": "2026-12-25T00:00:00Z", "message": {"content": format!("ok {i} {pad}")}}).to_string());
                body.push('\n');
            }
            std::fs::write(&sub, body).unwrap();
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 5.0;
        let mut k = Knobs::of(&dir, &Settings::empty());
        k.death_marks = vec!["rate limit reached".into()];
        let mut lanes = Lanes::default();
        let main_s = main_transcript.to_str().unwrap();

        let (r0, d0) = lanes.read(Some(1), Some(main_s), now, &k);
        assert_eq!(r0, Some(1));
        assert!(d0.is_empty());

        let append_row = |row: Value| {
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true);
            let mut f = fleetd_infra::fs::open_no_follow(&sub, &mut opts, false).unwrap();
            writeln!(f, "{row}").unwrap();
        };

        // Append 1 normal assistant line (~120 B): must read incrementally (< 8 KiB, not 64 KiB tail_bytes).
        append_row(json!({"type": "assistant", "timestamp": "2026-12-25T00:01:00Z", "message": {"content": "still working"}}));
        let mark = fleetd_infra::proc::thread_read_mark();
        let (r1, d1) = lanes.read(Some(1), Some(main_s), now, &k);
        let delta1 = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
        assert_eq!(r1, Some(1));
        assert!(d1.is_empty());

        // Append a rate-limit death record: must still detect death incrementally.
        append_row(json!({"type": "assistant", "isApiErrorMessage": true, "timestamp": "2026-12-25T00:02:00Z", "message": {"content": "rate limit reached"}}));
        let mark2 = fleetd_infra::proc::thread_read_mark();
        let (_, d2) = lanes.read(Some(1), Some(main_s), now, &k);
        let delta2 = fleetd_infra::proc::thread_read_delta(mark2).expect("/proc/thread-self/io rchar");
        assert_eq!(d2.len(), 1, "appended rate-limit death must be detected");

        // Append a non-assistant/user progress line: must preserve previous death verdict.
        append_row(json!({"type": "progress", "timestamp": "2026-12-25T00:02:01Z"}));
        let (_, d3) = lanes.read(Some(1), Some(main_s), now, &k);
        assert_eq!(d3.len(), 1, "progress record must not clear death verdict");

        // No single append fills the window, but together they push the error out of it.
        for _ in 0..2 {
            append_row(json!({"type": "progress", "text": "x".repeat(k.tail_bytes as usize / 2)}));
            let warm = lanes.read(Some(1), Some(main_s), now, &k);
            let cold = Lanes::default().read(Some(1), Some(main_s), now, &k);
            assert_eq!(warm, cold, "a cached error cannot outlive the transcript tail");
        }

        let _ = std::fs::remove_dir_all(&dir);
        assert!(delta1 < 8 * 1024, "append to 170 KiB subagent transcript read {delta1} B (expected < 8 KiB)");
        assert!(delta2 < 8 * 1024, "death append read {delta2} B (expected < 8 KiB)");
    }
}
