//! The provider meter catalogue: `fleetd/meters.json`'s contract and the one join rule a spend record needs.
//!
//! Gen3 `fleetd/meters.py::{catalog, _joins, declared}`. Two measured defects are why this contract lives in gen5 at
//! all (gen3 cured them on `origin/lane/keyspend-name-join-1203`):
//!
//! - **A display name is not an identity.** `keyspend` stamps a spend record entry with the catalogue row's display
//!   name, and every reader joined the record to the catalogue on that name. Renaming the Morph row therefore
//!   orphaned every entry written before the rename: the record still held the dollars, and the board read "no key
//!   spend reading" until a fresh pass rewrote the file (`68d8223bb9`). An entry now carries `reader` beside
//!   `provider` and `meter`, and joins on `(provider, reader)`; an entry written before that field existed joins on
//!   `(provider, name)` or on a name the row records in `was_named`, so records already on disk keep reading.
//! - **One identity, one row.** Two `keyspend` rows with different names and the same `(provider, reader)` are one
//!   identity: one record entry matches both and each row counts its dollars, reporting the spend twice. The
//!   catalogue REFUSES that pair at load, naming the row it collides with (`4712c4fc19`). The rule is keyspend's
//!   alone: other readers join on their own `field` and legitimately share `(provider, reader)` (capboard's
//!   per-minute axes).
//!
//! A row that cannot be read as declared fails where it is written, never as UNKNOWN forever.
//!
//! This module is the catalogue's validation, its join rule, and its readers: the key-spend dollars `fleet creds` and
//! the capacity board print, the money snapshot, the vendor probe's record, the usage reader's windows, the capacity
//! record's pool rooms (`board`) and the key budgets' per-minute axes (`capboard`), the last two from what the caller
//! already holds ([`Held`]).

use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The readers a row may name (gen3 `meters.READERS`).
pub const READERS: [&str; 7] = [
    "money", "vendor", "usage", "board", "capboard", "keyspend", "none",
];

/// Every field a row must carry (gen3 `meters.FIELDS`).
pub const FIELDS: [&str; 10] = [
    "provider", "name", "window", "reader", "source", "field", "models", "pool", "paid", "reset",
];

/// One priced model of a `keyspend` row: its price group and its list prices, USD per million tokens.
#[derive(Clone, Debug, PartialEq)]
pub struct Price {
    pub group: String,
    pub family: Option<String>,
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

/// One catalogue row, validated.
#[derive(Clone, Debug, PartialEq)]
pub struct MeterRow {
    pub provider: String,
    pub name: String,
    pub window: String,
    pub reader: String,
    pub source: String,
    pub field: String,
    pub models: String,
    pub pool: String,
    pub paid: bool,
    pub reset: String,
    /// A `keyspend` row with a note is display-only and never gates work.
    pub note: Option<String>,
    /// What a `none` reader's row is missing.
    pub missing: Option<String>,
    /// A binding `keyspend` row's daily dollar allowance.
    pub limit_usd: Option<f64>,
    pub reset_utc: Option<String>,
    pub pace_window_s: Option<f64>,
    pub model_share_pct: Option<BTreeMap<String, i64>>,
    pub prices: BTreeMap<String, Price>,
    /// Display names this row has carried before; a record entry written before `reader` existed still names one.
    pub was_named: Vec<String>,
}

impl MeterRow {
    /// Whether this row is the one a `keyspend` record entry belongs to (gen3 `meters._joins`).
    pub fn joins_keyspend_entry(&self, entry: &Map<String, Value>) -> bool {
        keyspend_entry_joins(entry, &self.provider, &self.reader, &self.name, &self.was_named)
    }
}

/// True when `entry` (a `keyspend` record entry) is this row's. PURE.
pub fn keyspend_entry_joins(entry: &Map<String, Value>, provider: &str, reader: &str, name: &str, was_named: &[String]) -> bool {
    if entry.get("provider").and_then(Value::as_str) != Some(provider) { return false; }
    match entry.get("reader").and_then(Value::as_str) {
        Some(held) => held == reader,
        None => entry.get("meter").and_then(Value::as_str).is_some_and(|l| l == name || was_named.iter().any(|old| old == l)),
    }
}

/// The validated catalogue: `windows` (name -> seconds) and `meters`, in catalogue order.
#[derive(Clone, Debug, PartialEq)]
pub struct MeterCatalog { pub windows: BTreeMap<String, i64>, pub meters: Vec<MeterRow> }

impl MeterCatalog {
    /// Validate a v1 catalogue document. The first bad row is named and refused, never read as UNKNOWN forever.
    pub fn parse(doc: &Value) -> Result<MeterCatalog, String> {
        let obj = doc.as_object().ok_or_else(|| "not a v1 meter catalog".to_string())?;
        if !fleetd_infra::json::py_eq_int(obj.get("v"), 1) { return Err("not a v1 meter catalog".into()); }
        let windows = obj.get("windows").and_then(Value::as_object).ok_or_else(|| "not a v1 meter catalog: no windows".to_string())?;
        let rows = obj.get("meters").and_then(Value::as_array).ok_or_else(|| "not a v1 meter catalog: no meters".to_string())?;
        let mut windows_out = BTreeMap::new();
        for (name, secs) in windows {
            let secs = secs.as_i64().ok_or_else(|| format!("window {name:?} is not whole seconds"))?;
            windows_out.insert(name.clone(), secs);
        }
        let (mut out, mut seen, mut keyspend_ident) = (Vec::with_capacity(rows.len()), BTreeSet::new(), BTreeMap::new());
        for (i, row) in rows.iter().enumerate() {
            let m = row.as_object().ok_or_else(|| format!("meter {i} is not an object"))?;
            let missing: Vec<&str> = FIELDS.iter().copied().filter(|f| !m.contains_key(*f)).collect();
            if !missing.is_empty() { return Err(format!("meter {i} lacks {}", missing.join(", "))); }
            let r = parse_row(m, &windows_out)?;
            if !seen.insert((r.provider.clone(), r.name.clone())) { return Err(format!("meter {}/{} declared twice", r.provider, r.name)); }
            if r.reader == "keyspend" {
                let ident = (r.provider.clone(), r.reader.clone());
                if let Some(first) = keyspend_ident.get(&ident) {
                    return Err(format!("meter {}/{} shares its (provider, reader) identity with {first}, and the keyspend reader joins on it, so one record entry would be counted twice", r.provider, r.name));
                }
                keyspend_ident.insert(ident, format!("{}/{}", r.provider, r.name));
            }
            out.push(r);
        }
        Ok(MeterCatalog { windows: windows_out, meters: out })
    }

    /// Validate a catalogue document from its JSON text.
    pub fn from_json(text: &str) -> Result<MeterCatalog, String> {
        Self::parse(&serde_json::from_str::<Value>(text).map_err(|e| format!("parse meters: {e}"))?)
    }

    /// The rows for a provider (and reader/source), in catalogue order (gen3 `meters.declared`).
    pub fn declared(&self, provider: Option<&str>, reader: Option<&str>, source: Option<&str>) -> Vec<&MeterRow> {
        self.meters.iter().filter(|r| provider.is_none_or(|p| r.provider == p) && reader.is_none_or(|rd| r.reader == rd) && source.is_none_or(|s| r.source == s)).collect()
    }
}

fn text(m: &Map<String, Value>, field: &str) -> Result<String, String> {
    m.get(field).and_then(Value::as_str).map(str::to_owned).ok_or_else(|| format!("{field} is not a string"))
}
fn number(value: Option<&Value>) -> Option<f64> { value.and_then(Value::as_f64) }

fn parse_row(m: &Map<String, Value>, windows: &BTreeMap<String, i64>) -> Result<MeterRow, String> {
    let (provider, name) = (text(m, "provider")?, text(m, "name")?);
    let label = format!("{provider}/{name}");
    let window = text(m, "window")?;
    if !windows.contains_key(&window) {
        let known: Vec<&str> = windows.keys().map(String::as_str).collect();
        return Err(format!("meter {label} names window {window:?} (not one of {})", known.join(", ")));
    }
    let reader = text(m, "reader")?;
    if !READERS.contains(&reader.as_str()) { return Err(format!("meter {label} names reader {reader:?}")); }
    let missing = m.get("missing").and_then(Value::as_str);
    if reader == "none" && missing.unwrap_or("").is_empty() { return Err(format!("meter {label} has no reader and does not say what is missing")); }
    let (note, limit_usd, mut prices) = (m.get("note").and_then(Value::as_str).map(str::to_owned), number(m.get("limit_usd")), BTreeMap::new());
    if reader == "keyspend" {
        let priced = m.get("prices").and_then(Value::as_object);
        if (note.is_none() && limit_usd.is_none()) || priced.is_none_or(|p| p.is_empty()) {
            return Err(format!("meter {label} reads dollars but states no limit_usd for a binding meter or no priced model (group, input, cached_input, output)"));
        }
        let mut groups = BTreeSet::new();
        for (model, price) in priced.expect("checked non-empty") {
            let p = price.as_object().ok_or_else(|| format!("meter {label} price {model} is not an object"))?;
            let group = p.get("group").and_then(Value::as_str).filter(|g| !g.trim().is_empty()).ok_or_else(|| format!("meter {label} price {model} names no group"))?;
            let price_of = |key: &str| number(p.get(key)).ok_or_else(|| format!("meter {label} price {model} names no {key} price"));
            if !groups.insert(group.to_string()) { return Err(format!("meter {label} must map each price group to exactly one model")); }
            prices.insert(model.clone(), Price { group: group.to_string(), family: p.get("family").and_then(Value::as_str).map(str::to_owned), input: price_of("input")?, cached_input: price_of("cached_input")?, output: price_of("output")? });
        }
    }
    let was_named = m.get("was_named").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    Ok(MeterRow {
        provider, name, window, reader, source: text(m, "source")?, field: text(m, "field")?, models: text(m, "models")?,
        pool: text(m, "pool")?, paid: m.get("paid").and_then(Value::as_bool).unwrap_or(true), reset: text(m, "reset")?,
        note, missing: missing.map(str::to_owned), limit_usd, reset_utc: m.get("reset_utc").and_then(Value::as_str).map(str::to_owned),
        pace_window_s: number(m.get("pace_window_s")),
        model_share_pct: m.get("model_share_pct").and_then(Value::as_object).map(|o| o.iter().filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n))).collect()),
        prices, was_named,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// The reader: the `fleet creds` answer's `provider_meters`, from the catalogue on disk and the key spend record.
//
// This is the production caller the catalogue contract needs. It loads `<state root>/meters.json`, reads the key-429
// pass's record (`<state root>/.state/keyspend.json`, gen3 `keyspend.record_path`), and JOINS each record entry to its
// row through `keyspend_entry_joins`: an entry written before the `reader` field existed joins on its row's name or a
// name the row records in `was_named`, so a row renamed after the entry was written still counts its dollars (gen3
// `68d8223bb9`). A reader this duty has not built answers UNKNOWN with the reason, never a number, and a `none` row
// carries the catalogue's own `missing` note.

use crate::pools::span;
use fleetd_infra::time::UtcTimestamp;

/// What one reading measured, or why it measured nothing (gen3 `meters.meter`'s keyword arguments).
#[derive(Clone, Debug, Default)]
struct Measurement {
    used_pct: Option<f64>,
    reset_at: Option<f64>,
    read_at: Option<f64>,
    why: Option<String>,
    observation: Option<String>,
    next_probe_at: Option<f64>,
    source: Option<String>,
}

/// One epoch second as gen3's `pk.epoch_ts` prints it (`2026-12-03T20:00:00Z`).
fn stamp(t: f64) -> String {
    let secs = t.floor();
    let nanos = ((t - secs) * 1e9).round().clamp(0.0, 999_999_999.0) as u32;
    UtcTimestamp::from_unix_parts(secs as i64, nanos)
        .map(|u| u.format_utc_seconds())
        .unwrap_or_else(|| format!("{t}"))
}

/// One meter's state on one account, as the `fleet creds` answer carries it (gen3 `meters.meter`): READ only with a
/// measured value or an advisory observation, else UNKNOWN with its `why`.
fn reading(row: &MeterRow, now: f64, m: Measurement, max_age_s: f64) -> Value {
    let mut used = m.used_pct.filter(|v| v.is_finite());
    let mut why = m.why;
    let mut probe = m.next_probe_at;
    let mut walled_then = None;
    // A RESET SCHEDULES A PROBE, NEVER A RELEASE (gen3 meters.meter, meld-1795545039): a reading that said spent before
    // its reset passed is UNKNOWN until a reading taken after that reset, and its probe is due now.
    if used.is_some_and(|u| u >= 100.0)
        && m.reset_at.is_some_and(|r| r <= now)
        && m.read_at.is_none_or(|at| at < m.reset_at.unwrap_or(now))
    {
        walled_then = used;
        used = None;
        why = Some(format!(
            "read {}% used before its reset {} passed; a reset schedules a probe, never a release: UNKNOWN until a \
             reading taken after it",
            walled_then.map(|u| format!("{u}")).unwrap_or_default(),
            stamp(m.reset_at.unwrap_or(now))
        ));
        probe = Some(now);
    }
    let state = if used.is_some() || m.observation.is_some() {
        "READ"
    } else {
        "UNKNOWN"
    };
    let why = why.or_else(|| {
        (state == "UNKNOWN").then(|| {
            format!(
                "the {} reader's {:?} window reads no value for this account",
                row.reader, row.field
            )
        })
    });
    let age = m.read_at.map(|at| (now - at).max(0.0));
    let stale = state == "READ" && age.is_some_and(|a| a > max_age_s);
    let mut out = json!({
        "provider": row.provider, "name": row.name, "window": row.window, "field": row.field,
        "pool": row.pool, "paid": row.paid, "reader": row.reader,
        "source": m.source.clone().unwrap_or_else(|| row.source.clone()),
        "state": state, "used_pct": used,
        "left_pct": used.map(|u| ((100.0 - u).max(0.0) * 10.0).round() / 10.0),
        "reset_at": m.reset_at, "read_at": m.read_at, "age_s": age, "stale": stale, "why": why,
        "next_probe_at": probe, "awaiting_probe": walled_then.is_some(), "last_used_pct": walled_then,
    });
    if let Some(note) = &row.note {
        out["note"] = json!(note);
        out["observation"] = json!(m.observation);
    }
    out
}

/// A row no reader holds a reading of: UNKNOWN, naming the row's own `missing` note first.
fn unknown_reading(row: &MeterRow, now: f64, why: String) -> Value {
    reading(
        row,
        now,
        Measurement {
            why: Some(why),
            ..Measurement::default()
        },
        0.0,
    )
}

/// The consumers' one-word verdict per pool over one account's binding meters (gen3 `meters.can_work`): a meter at
/// 100% with its reset ahead walls the pool until the latest such reset; else any UNKNOWN or stale meter makes it
/// UNKNOWN, never yes.
pub fn can_work(meters: &[Value], now: f64) -> Value {
    let binding: Vec<&Value> = meters.iter().filter(|m| m.get("note").is_none()).collect();
    let is_wall = |m: &Value| {
        m["used_pct"].as_f64().is_some_and(|u| u >= 100.0)
            && (m["reset_at"].is_null() || m["reset_at"].as_f64().is_some_and(|r| r > now))
    };
    let mut pools: Vec<&str> = binding.iter().filter_map(|m| m["pool"].as_str()).collect();
    pools.sort_unstable();
    pools.dedup();
    let mut out = Map::new();
    for pool in pools {
        let rows: Vec<&Value> = binding.iter().copied().filter(|m| m["pool"].as_str() == Some(pool)).collect();
        let walls: Vec<&Value> = rows.iter().copied().filter(|m| is_wall(m)).collect();
        if !walls.is_empty() {
            let dated: Vec<f64> = walls.iter().filter_map(|m| m["reset_at"].as_f64()).collect();
            let until = (dated.len() == walls.len()).then(|| dated.iter().copied().fold(f64::MIN, f64::max));
            let room: Vec<String> = rows.iter().filter(|m| !is_wall(m) && m["state"] == "READ")
                .filter_map(|m| m["left_pct"].as_f64().map(|l| format!("{} {l}% left", m["name"].as_str().unwrap_or("?")))).collect();
            let names: Vec<&str> = walls.iter().filter_map(|m| m["name"].as_str()).collect();
            let resets: Vec<String> = walls.iter().map(|m| m["reset_at"].as_f64().map_or("UNKNOWN (no reset read)".into(), stamp)).collect();
            out.insert(pool.to_string(), json!({"can": false, "until": until, "why": format!(
                "the {} meter{} {} 100% used until {}{}", names.join(", "), if names.len() == 1 { "" } else { "s" },
                if names.len() == 1 { "is" } else { "are" }, resets.join(", "),
                if room.is_empty() { String::new() } else { format!("; {}", room.join(", ")) })}));
            continue;
        }
        let unread: Vec<&str> = rows.iter().filter(|m| m["state"] != "READ").filter_map(|m| m["name"].as_str()).collect();
        let stale: Vec<String> = rows.iter().filter(|m| m["state"] == "READ" && m["stale"].as_bool().unwrap_or(false))
            .map(|m| format!("{} (read {} ago)", m["name"].as_str().unwrap_or("?"), m["age_s"].as_f64().map_or("at an unknown time".into(), span))).collect();
        if !unread.is_empty() || !stale.is_empty() {
            let mut why = Vec::new();
            if !unread.is_empty() { why.push(format!("{} UNKNOWN", unread.join(", "))); }
            if !stale.is_empty() { why.push(format!("{} stale", stale.join(", "))); }
            out.insert(pool.to_string(), json!({"can": Value::Null, "until": Value::Null, "why": why.join("; ")}));
            continue;
        }
        out.insert(pool.to_string(), json!({"can": true, "until": Value::Null, "why": Value::Null}));
    }
    Value::Object(out)
}

/// The key-429 pass's record (`<state root>/.state/keyspend.json`), or why it did not read.
fn load_keyspend(root: &Path, rel: &str) -> Result<Option<Value>, String> {
    let path = root.join(rel);
    let bytes = match fleetd_infra::fs::read_no_follow(&path, RECORD_MAX_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("the key spend record did not read ({e})")),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("the key spend record did not read ({e})"))?;
    if !fleetd_infra::json::py_eq_int(doc.get("v"), 1)
        || !doc.get("keys").is_some_and(Value::is_object)
    {
        return Ok(None);
    }
    Ok(Some(doc))
}

/// Each key's observed daily dollars, one account per (cred, model) the row prices (gen3 `meters._keyspend`). The join
/// is the contract above: `(provider, reader)` when the entry carries its reader, else the row's name or `was_named`.
fn keyspend_readings(
    rows: &[&MeterRow],
    record: Option<&Value>,
    now: f64,
    sample_s: f64,
) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let Some(doc) = record else {
        return (
            BTreeMap::new(),
            Some("the key spend record did not read (the key-429 pass has not written it)".into()),
        );
    };
    let Some(keys) = doc.get("keys").and_then(Value::as_object) else {
        return (
            BTreeMap::new(),
            Some("the key spend record did not read (it has no keys object)".into()),
        );
    };
    let at = doc.get("at").and_then(Value::as_f64);
    let next_probe = at.map(|a| a + sample_s);
    let max_age_s = 3.0 * sample_s; // gen3 meters.bounds: three missed key-429 passes
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (cred, key) in keys {
        let Some(entry) = key.as_object() else { continue };
        for row in rows {
            if !keyspend_entry_joins(entry, &row.provider, &row.reader, &row.name, &row.was_named) {
                continue;
            }
            let unread: Vec<&str> = entry
                .get("unread")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let why = (!unread.is_empty()).then(|| format!("a source did not read: {}", unread.join("; ")));
            let day_start = entry.get("day_start").and_then(Value::as_f64);
            let usd = entry.get("usd").and_then(Value::as_f64);
            let measurement = if row.note.is_some() {
                let has_gap = |v: Option<&Value>| match v {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::Array(a)) => !a.is_empty(),
                    _ => false,
                };
                let gaps = has_gap(entry.get("unseen")) || has_gap(entry.get("unpriced"));
                let observation = match (why.is_none(), usd.filter(|u| u.is_finite() && *u >= 0.0), day_start) {
                    (true, Some(u), Some(start)) => {
                        let mut shown = (u * 100.0).round() / 100.0;
                        if gaps && shown > u {
                            shown -= 0.01; // do not round a lower bound up
                        }
                        Some(format!(
                            "key total: {}${shown:.2} observed since {}{}",
                            if gaps { "at least " } else { "" },
                            stamp(start),
                            if gaps { " (incomplete coverage)" } else { "" }
                        ))
                    }
                    _ => None,
                };
                Measurement {
                    read_at: at,
                    why,
                    observation,
                    next_probe_at: next_probe,
                    ..Measurement::default()
                }
            } else {
                let source = match (usd, row.limit_usd, day_start) {
                    (Some(u), Some(limit), Some(start)) => Some(format!(
                        "keyspend (${u:.2} of ${limit} at list price since {})"
                    , stamp(start))),
                    _ => Some("keyspend".to_string()),
                };
                Measurement {
                    used_pct: if why.is_some() {
                        None
                    } else {
                        entry.get("used_pct").and_then(Value::as_f64)
                    },
                    reset_at: entry.get("reset_at").and_then(Value::as_f64),
                    read_at: at,
                    why,
                    source,
                    next_probe_at: next_probe,
                    ..Measurement::default()
                }
            };
            for model in row.prices.keys() {
                out.entry(format!("{cred}/{model}"))
                    .or_default()
                    .push(reading(row, now, measurement.clone(), max_age_s));
            }
        }
    }
    (out, None)
}

/// `~/x` beneath the fleet user's home; anything else as typed (gen3's `pk` path expansion).
pub fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// One reader's bounds: (max age of a fresh reading, seconds; probe period, seconds or None). Gen3 `meters.bounds` over
/// `_BOUNDS`: the money pass's own interval sets both (two missed passes), the vendor and usage records carry their max
/// age and probe period as separate shipped settings, and every other reader falls back to an hour.
fn bounds(s: &Settings, reader: &str) -> (f64, Option<f64>) {
    let number = |key: &str, fallback: f64| s.number(key).unwrap_or(fallback);
    match reader {
        "money" => {
            let period = number("moneyread.interval_s", 1800.0);
            (2.0 * period, Some(period))
        }
        "vendor" => (
            number("vendorread.max_age_s", 2400.0),
            Some(number("vendorread.poll_s", 600.0)),
        ),
        "usage" => (
            number("orcaread.max_age_s", 1200.0),
            Some(number("usageread.interval_s", 600.0)),
        ),
        "capboard" => (number("proxyusage.axes_max_age_s", 3600.0), None),
        _ => (3600.0, None),
    }
}

// Gen3 moneyread.SNAPSHOT_VERSION (the vendor record's version is vendorread::RECORD_V, read by vendorread::load).
const MONEY_SNAPSHOT_VERSION: u64 = 1;

/// The bound a versioned reader record is read under. Gen3's `pk.open_regular` refuses anything but a regular file at
/// the final component; the byte bound is gen5's addition, and 4 MiB is far above the readings these records carry.
const RECORD_MAX_BYTES: u64 = 4 << 20;

/// One versioned JSON record a reader keeps, or why it did not read. An absent file is `Ok(None)`; the reader's own
/// sentence names the absence, never a bare "unbuilt".
pub(crate) fn load_record(
    path: &Path,
    what: &str,
    version: u64,
    check_shape: impl FnOnce(&Value) -> Result<(), &'static str>,
) -> Result<Option<Value>, String> {
    // A missing record is the reader's own absence; any other read failure (a symlink, a special file, a record over the
    // bound) is UNKNOWN naming why, never an error that stops `fleet creds`.
    let bytes = match fleetd_infra::fs::read_no_follow(path, RECORD_MAX_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{what} did not read ({e})")),
    };
    let doc: Value =
        fleetd_infra::json::decode(&bytes).map_err(|e| format!("{what} did not read ({e})"))?;
    if !fleetd_infra::json::py_eq_int(doc.get("v"), version as i64) {
        return Err(format!("{what} did not read (expected version {version})"));
    }
    check_shape(&doc).map_err(|why| format!("{what} did not read ({why})"))?;
    Ok(Some(doc))
}

/// The money readers' snapshot -> each account's declared meters (gen3 `meters._money`/`money_record_meters`). The record's
/// `reader` matches the row's `source`, and its window `label` matches the row's `field`. A record whose last probe
/// failed reads UNKNOWN naming the status, never its last percent; an account the record cannot name is skipped.
fn money_readings(rows: &[&MeterRow], snap: Option<&Value>, read_why: Option<String>, now: f64, s: &Settings) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let Some(snap) = snap else {
        return (BTreeMap::new(), Some(read_why.unwrap_or_else(|| "the money readers' snapshot did not read".into())));
    };
    let (max_age_s, period) = bounds(s, "money");
    let next_probe = snap["ts"].as_f64().zip(period).map(|(ts, p)| ts + p);
    let mut out = BTreeMap::new();
    for rec in snap["readings"].as_array().into_iter().flatten() {
        let account = rec["account"].as_str().unwrap_or_default();
        if account.is_empty() || account == "00000000" { continue; }
        let reader = rec["reader"].as_str().unwrap_or_default();
        let mine: Vec<&MeterRow> = rows.iter().copied().filter(|r| r.source == reader).collect();
        if mine.is_empty() { continue; }
        out.insert(account.to_owned(), money_record_meters(rec, &mine, now, max_age_s, next_probe));
    }
    (out, None)
}

/// gen3 `meters.money_record_meters`: one money-snapshot record -> the declared meters it carries, one per row.
pub(crate) fn money_record_meters(rec: &Value, rows: &[&MeterRow], now: f64, max_age_s: f64, next_probe: Option<f64>) -> Vec<Value> {
    let wins: BTreeMap<&str, &Value> = rec["windows"].as_array().into_iter().flatten().filter_map(|w| w["label"].as_str().map(|l| (l, w))).collect();
    let status = rec["status"].as_str().unwrap_or_default();
    let unread = (!matches!(status, "ok" | "exhausted")).then(|| format!("the reader's last probe failed ({})", if status.is_empty() { "no status" } else { status }));
    let measured_at = rec["measured_at"].as_f64();
    rows.iter().map(|row| {
        let w = wins.get(row.field.as_str()).copied();
        let source = w.map(|w| format!("{} ({})", row.source, w["source"].as_str().unwrap_or("measured")));
        reading(row, now, Measurement { used_pct: unread.is_none().then(|| w.and_then(|w| w["used_percent"].as_f64())).flatten(), reset_at: w.and_then(|w| w["reset_at"].as_f64()), read_at: measured_at, why: unread.clone(), next_probe_at: next_probe, source, ..Measurement::default() }, max_age_s)
    }).collect()
}

/// The catalogue as this root reads it (gen3 `meters.catalog`): the shipped one, or the override beneath the state root.
pub(crate) fn catalog(root: &Path, s: &Settings) -> Result<MeterCatalog, String> {
    MeterCatalog::from_json(&catalog_text(root, s)?)
}

fn vendor_readings(rows: &[&MeterRow], record: Option<&Value>, read_why: Option<String>, now: f64, s: &Settings) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let Some(record) = record else {
        return (BTreeMap::new(), Some(read_why.unwrap_or_else(|| "the vendor meter record did not read (the reader has not run)".into())));
    };
    let (max_age_s, period) = bounds(s, "vendor");
    let at = record["at"].as_f64();
    let next_probe = at.zip(period).map(|(at, p)| at + p);
    let mut out = BTreeMap::new();
    for (provider, slot) in record["providers"].as_object().into_iter().flatten() {
        let mine: Vec<&MeterRow> = rows.iter().copied().filter(|r| r.source == *provider).collect();
        for (label, acct) in slot["accounts"].as_object().into_iter().flatten() {
            let wins: BTreeMap<&str, &Value> = acct["windows"].as_array().into_iter().flatten().filter_map(|w| w["label"].as_str().map(|l| (l, w))).collect();
            let why = acct["why"].as_str().map(|w| format!("the vendor probe failed ({w})"));
            let ms = mine.iter().map(|row| {
                let w = wins.get(row.field.as_str()).copied();
                reading(row, now, Measurement { used_pct: w.and_then(|w| w["used_percent"].as_f64()), reset_at: w.and_then(|w| w["reset_at"].as_f64()), read_at: at, why: why.clone(), next_probe_at: next_probe, ..Measurement::default() }, max_age_s)
            }).collect();
            out.insert(label.clone(), ms);
        }
    }
    (out, None)
}

fn unread_window(field: &str, read_at: Option<f64>, now: f64, failed: Option<&str>) -> String {
    let said = match read_at {
        None => format!("no reading of its '{field}' window"),
        Some(at) => format!("the last good read, {} ago, carried no '{field}' window", span((now - at).max(0.0))),
    };
    match failed { Some(why) => format!("{said}; reads since fail: {why}"), None => said }
}

/// The measured keys the common capacity record still pools, when its record is fresh enough to judge membership. A
/// missing, malformed or stale record is no evidence of retirement, so it filters nothing.
fn pooled_keys(root: &Path, s: &Settings, now: f64) -> Option<BTreeSet<String>> {
    let path = s.path(root, "planner.pace_record");
    let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, max, false).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    if doc["fresh_until"].as_f64().is_some_and(|until| until <= now) { return None; }
    Some(doc["pools"].as_array().into_iter().flatten()
        .flat_map(|p| p["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned)).collect())
}

fn usage_readings(rows: &[&MeterRow], accounts: Result<&[crate::creds::Account], &str>, now: f64, s: &Settings,
                  pooled: Option<&BTreeSet<String>>) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let accounts = match accounts { Ok(a) => a, Err(why) => return (BTreeMap::new(), Some(why.to_owned())) };
    let (max_age_s, period) = bounds(s, "usage");
    let mut out = BTreeMap::new();
    for acct in accounts {
        // A stale usage row of an account the capacity record no longer pools is a retired meter, not a live account:
        // it leaves `fleet creds` instead of printing forever (bott@ 577 h and tobb@ 542 h, 12-11). A fresh record that
        // cannot say membership filters nothing.
        let key = crate::publisher::measured_key(&acct.account);
        let stale = acct.read_at.is_none_or(|at| now - at > max_age_s);
        if stale && pooled.is_some_and(|keys| !keys.contains(&key)) { continue; }
        let wins: BTreeMap<&str, Option<f64>> = acct.windows.iter().map(|(l, left, _)| (l.as_str(), *left)).collect();
        let resets: BTreeMap<&str, Option<f64>> = acct.windows.iter().map(|(l, _, r)| (l.as_str(), *r)).collect();
        let next_probe = acct.read_at.zip(period).map(|(at, p)| at + p);
        let ms = rows.iter().map(|row| {
            let left = wins.get(row.field.as_str()).copied().flatten();
            let why = (!wins.contains_key(row.field.as_str())).then(|| unread_window(&row.field, acct.read_at, now, acct.why.as_deref()));
            reading(row, now, Measurement { used_pct: left.map(|l| 100.0 - l), reset_at: resets.get(row.field.as_str()).copied().flatten(), read_at: acct.read_at, why, next_probe_at: next_probe, ..Measurement::default() }, max_age_s)
        }).collect();
        out.insert(acct.account.clone(), ms);
    }
    (out, None)
}

/// The reason a row's reader has no reading: the catalogue's `missing` first, then the reader's own why.
fn no_reading_why(row: &MeterRow, reader_whys: &BTreeMap<&str, String>, fallback: &str) -> String {
    row.missing
        .clone()
        .or_else(|| reader_whys.get(row.reader.as_str()).cloned())
        .unwrap_or_else(|| fallback.to_string())
}

/// gen3's catalogue (its package file fleetd/meters.json, beside meters.py; copied at gen3 6eda4360), shipped inside gen5:
/// what an empty `planner.meters_catalog` reads, so a state root that holds no catalogue still reads the providers' meters.
/// A non-empty setting names an override file beneath the state root.
pub const SHIPPED_CATALOG: &str = include_str!("meters.json");

/// The catalogue's text: the shipped one when `planner.meters_catalog` is empty, else the override file beneath the state
/// root through the base crate's no-follow read, bounded by `planner.meters_catalog_max_bytes`.
fn catalog_text(root: &Path, s: &Settings) -> Result<String, String> {
    if s.text("planner.meters_catalog").is_empty() {
        return Ok(SHIPPED_CATALOG.to_owned());
    }
    let path = s.path(root, "planner.meters_catalog");
    let max = s.number("planner.meters_catalog_max_bytes").unwrap_or_default() as u64;
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, max, false)
        .map_err(|e| format!("the meter catalogue {} did not read ({e})", path.display()))?;
    String::from_utf8(bytes).map_err(|e| format!("the meter catalogue {} is not UTF-8 ({e})", path.display()))
}

/// What the resident's own passes hold for the `board` and `capboard` readers, from the caller that holds them (gen3
/// `meters.read`'s `rooms`, `rooms_why`, `seat_rows` and `budgets` keywords). Not in hand, each reader says why.
#[derive(Default)]
pub struct Held<'a> {
    /// The capacity record's pool rooms (`crate::pools::Pool::room`, gen3 `capacity.held_pools`' rooms), or None.
    pub rooms: Option<Vec<&'a Map<String, Value>>>,
    pub rooms_why: Option<String>,
    /// The key budgets over the register's seats (`crate::keybudget::read`, gen3 `capboard._budget` over its seat rows), or
    /// None; with each seat's `provider`, which names the catalogue `source` a budget's seats spend.
    pub budgets: Option<Value>,
    pub providers: BTreeMap<String, String>,
    pub seats_why: Option<String>,
}

/// gen3 `meters._board`: each account row of the rooms of a row's family (its `source`), its meters joined by `kind` to the
/// row's `field`, read at the row's `observed_at`, the next probe due at the room's `fresh_until`. A family whose rooms
/// read no account says why from its room's own words, never a bare "no account read".
fn board_readings(rows: &[&MeterRow], held: &Held, now: f64, s: &Settings) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let Some(rooms) = held.rooms.as_ref() else {
        return (BTreeMap::new(), Some(held.rooms_why.clone().unwrap_or_else(|| "no resident capacity pass in hand".into())));
    };
    let (max_age_s, _) = bounds(s, "board");
    let (mut out, mut whys) = (BTreeMap::new(), Vec::new());
    let families: BTreeSet<&str> = rows.iter().map(|r| r.source.as_str()).collect();
    for family in families {
        let mine: Vec<&MeterRow> = rows.iter().copied().filter(|r| r.source == family).collect();
        let mine_rooms: Vec<&&Map<String, Value>> = rooms.iter().filter(|r| r.get("family").and_then(Value::as_str) == Some(family)).collect();
        let mut read = 0;
        for room in &mine_rooms {
            let probe = room.get("fresh_until").and_then(Value::as_f64);
            for a in room.get("account_rows").and_then(Value::as_array).into_iter().flatten().filter(|a| a.is_object()) {
                let kinds: BTreeMap<&str, &Value> = a["meters"].as_array().into_iter().flatten()
                    .filter_map(|m| m["kind"].as_str().map(|k| (k, m))).collect();
                let at = a["observed_at"].as_f64();
                let ms = mine.iter().map(|r| {
                    let m = kinds.get(r.field.as_str());
                    let got = Measurement { used_pct: m.and_then(|m| m["used_pct"].as_f64()), reset_at: m.and_then(|m| m["reset_at"].as_f64()),
                                            read_at: at, next_probe_at: probe, ..Measurement::default() };
                    reading(r, now, got, max_age_s)
                }).collect();
                out.insert(a["label"].as_str().unwrap_or("None").to_owned(), ms);
                read += 1;
            }
        }
        if read == 0 {
            let said = mine_rooms.iter().find_map(|r| r.get("says").and_then(Value::as_str).filter(|w| !w.is_empty()));
            whys.push(if mine_rooms.is_empty() {
                format!("the capacity board holds no {family} pool this pass")
            } else {
                format!("the capacity board's {family} pool reads no account: {}", said.unwrap_or("its room names none"))
            });
        }
    }
    (out, (!whys.is_empty()).then(|| whys.join("; ")))
}

/// gen3 `meters._capboard`: per key budget whose seats spend a row's `source` (each seat's provider, else the budget's own),
/// the per-minute axis the row's `field` names (`in_uncached` -> `uncached_input`, `out_total` -> `output`) as the peak
/// share of its card's limit, reset at the next minute. Axes not measured read UNKNOWN with their own why.
fn capboard_readings(rows: &[&MeterRow], held: &Held, now: f64, s: &Settings) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let Some(budgets) = held.budgets.as_ref() else {
        return (BTreeMap::new(), Some(held.seats_why.clone().unwrap_or_else(|| "no seat rows in hand for capboard per-minute budget".into())));
    };
    if !budgets.is_object() || budgets["why"].as_str().is_some() {
        return (BTreeMap::new(), Some(budgets["why"].as_str().unwrap_or("capboard per-minute budget did not read").to_owned()));
    }
    let (max_age_s, _) = bounds(s, "capboard");
    let reset_at = ((now / 60.0).floor() + 1.0) * 60.0;
    let said = |v: &Value| v.as_str().filter(|t| !t.is_empty()).map(str::to_owned);
    let mut out = BTreeMap::new();
    for pool in budgets["pools"].as_array().into_iter().flatten().filter(|p| p.is_object()) {
        let mut named: BTreeSet<String> = pool["seats"].as_array().into_iter().flatten().filter_map(Value::as_str)
            .filter_map(|seat| held.providers.get(seat)).filter(|p| !p.is_empty()).cloned().collect();
        if named.is_empty() {
            named.extend(said(&pool["provider"]));
        }
        let mine: Vec<&MeterRow> = rows.iter().copied().filter(|r| named.contains(&r.source)).collect();
        if mine.is_empty() {
            continue;
        }
        let axes = if pool["axes"].is_object() { pool["axes"].clone() } else { json!({}) };
        let mut creds: Vec<String> = pool["credentials"].as_array().into_iter().flatten()
            .map(|c| c.as_str().map_or_else(|| c.to_string(), str::to_owned)).collect();
        creds.sort();
        let creds = if creds.is_empty() { "unknown".to_owned() } else { creds.join("+") };
        let account = match said(&pool["upstream_model"]).or_else(|| said(&axes["family"])) {
            Some(model) => format!("{creds}/{model}"),
            None => creds,
        };
        let ms = if axes["state"] == "measured" {
            let through = axes["through"].as_f64();
            let source = said(&axes["card"]).map_or_else(|| "capboard".to_owned(), |c| format!("capboard ({c})"));
            mine.iter().map(|r| {
                let axis = match r.field.as_str() { "in_uncached" => Some("uncached_input"), "out_total" => Some("output"), _ => None };
                let used = axis.and_then(|k| axes[k]["peak_share"].as_f64()).map(|share| (share * 1000.0).round() / 10.0);
                let why = used.is_none().then(|| said(&axes["limits_why"])
                    .unwrap_or_else(|| format!("capboard states no {} limit", axis.unwrap_or(r.field.as_str()))));
                let got = Measurement { used_pct: used, reset_at: Some(reset_at), read_at: through, why, next_probe_at: through.map(|t| t + 60.0),
                                        source: Some(source.clone()), ..Measurement::default() };
                reading(r, now, got, max_age_s)
            }).collect()
        } else {
            let why = said(&axes["why"]).unwrap_or_else(|| "capboard per-minute axes UNKNOWN".to_owned());
            mine.iter().map(|r| reading(r, now, Measurement { why: Some(why.clone()), ..Measurement::default() }, max_age_s)).collect()
        };
        out.insert(account, ms);
    }
    (out, None)
}

/// The `fleet creds` answer's `provider_meters`: every provider the catalogue declares, each with the accounts its
/// readers hold, or UNKNOWN with the reason. PURE but for the records it reads (catalogue, key spend, money snapshot,
/// vendor probe, usage reader) and what the caller holds for the board and capboard readers (`held`).
pub fn read(root: &Path, s: &Settings, now: f64, held: &Held) -> Result<Vec<Value>, String> {
    let text = catalog_text(root, s)?;
    let cat = MeterCatalog::from_json(&text)?;
    crate::keyspend::refresh_if_sources(root, s, &cat, now);
    let (record, record_why) = match load_keyspend(root, &s.text("planner.keyspend_record")) {
        Ok(r) => (r, None),
        Err(why) => (None, Some(why)),
    };
    let keyspend_sample_s = s.number("bones.key429.sample_s").unwrap_or(3600.0);
    let money = load_record(
        &s.path(root, "planner.money_record"),
        "the money readers' snapshot",
        MONEY_SNAPSHOT_VERSION,
        |doc| {
            doc["readings"]
                .is_array()
                .then_some(())
                .ok_or("expected a readings array")
        },
    );
    let vendor = crate::vendorread::load(root, s);
    let usage = crate::creds::read_accounts(&expand(&s.text("planner.usage_record"))).map(|(accounts, _record)| accounts);
    let pooled = pooled_keys(root, s, now);
    let mut providers: Vec<(String, Vec<&MeterRow>)> = Vec::new();
    for row in &cat.meters {
        match providers.iter_mut().find(|(p, _)| *p == row.provider) {
            Some((_, rows)) => rows.push(row),
            None => providers.push((row.provider.clone(), vec![row])),
        }
    }
    let mut out = Vec::new();
    for (provider, rows) in providers {
        let mut readers: Vec<&str> = Vec::new();
        for row in &rows {
            if !readers.contains(&row.reader.as_str()) {
                readers.push(row.reader.as_str());
            }
        }
        let mut by_acct: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut whys: Vec<String> = Vec::new();
        let mut reader_whys: BTreeMap<&str, String> = BTreeMap::new();
        for reader in readers {
            let mine: Vec<&MeterRow> = rows.iter().copied().filter(|r| r.reader == reader).collect();
            let (got, why) = match reader {
                "keyspend" => keyspend_readings(&mine, record.as_ref(), now, keyspend_sample_s),
                "money" => {
                    let snapped = money.as_ref().ok().and_then(Option::as_ref);
                    money_readings(
                        &mine,
                        snapped,
                        money.as_ref().err().cloned(),
                        now,
                        s,
                    )
                }
                "vendor" => vendor_readings(
                    &mine,
                    vendor.as_ref().ok().and_then(Option::as_ref),
                    vendor.as_ref().err().cloned(),
                    now,
                    s,
                ),
                "usage" => usage_readings(&mine, usage.as_deref().map_err(String::as_str), now, s, pooled.as_ref()),
                "board" => board_readings(&mine, held, now, s),
                "capboard" => capboard_readings(&mine, held, now, s),
                // `none` (the catalogue admits only READERS): each meter says its own `missing`.
                _ => (BTreeMap::new(), None),
            };
            for (account, ms) in got {
                by_acct.entry(account).or_default().extend(ms);
            }
            if let Some(why) = why {
                whys.push(format!("{reader} reader: {why}"));
                reader_whys.insert(reader, why);
            }
        }
        if let Some(why) = &record_why {
            whys.push(format!("keyspend reader: {why}"));
            reader_whys.insert("keyspend", why.clone());
        }
        let mut accounts = Vec::new();
        for (account, mut ms) in by_acct {
            let have: BTreeSet<String> = ms
                .iter()
                .filter_map(|m| m["name"].as_str().map(str::to_owned))
                .collect();
            for row in &rows {
                if have.contains(&row.name) {
                    continue;
                }
                let why = no_reading_why(
                    row,
                    &reader_whys,
                    &format!("the {} reader holds no reading of this account", row.reader),
                );
                ms.push(unknown_reading(row, now, why));
            }
            ms.sort_by_key(|m| {
                rows.iter()
                    .position(|r| Some(r.name.as_str()) == m["name"].as_str())
                    .unwrap_or(usize::MAX)
            });
            accounts.push(json!({"account": account, "meters": ms, "can_work": can_work(&ms, now)}));
        }
        if accounts.is_empty() {
            let ms: Vec<Value> = rows
                .iter()
                .map(|r| unknown_reading(r, now, no_reading_why(r, &reader_whys, "no account read")))
                .collect();
            accounts.push(json!({"account": Value::Null, "meters": ms, "can_work": can_work(&ms, now)}));
        }
        out.push(json!({
            "provider": provider, "declared": true, "accounts": accounts,
            "why": if whys.is_empty() { Value::Null } else { json!(whys.join("; ")) },
        }));
    }
    Ok(out)
}

/// The capacity board's key-spend notes (gen3 `meters.keyspend_notes`): the advisory `keyspend` rows' own words, from
/// the same reader `fleet creds` reads, printed on the board and never a pool or a lane clamp. An unread catalogue or
/// record is one UNKNOWN line, the way gen3's board carries the reader's failure.
pub fn keyspend_notes(root: &Path, s: &Settings, now: f64) -> Vec<String> {
    // An unread catalogue is one UNKNOWN line on the board, as gen3's board carries the failure.
    let cat = match catalog_text(root, s)
        .and_then(|text| {
            fleetd_infra::json::decode::<Value>(text.as_bytes()).map_err(|e| format!("the meter catalogue did not read ({e})"))
        })
        .and_then(|doc| MeterCatalog::parse(&doc))
    {
        Ok(cat) => cat,
        Err(why) => return vec![format!("UNKNOWN: the key spend meter did not read ({why})")],
    };
    let rows: Vec<&MeterRow> = cat
        .meters
        .iter()
        .filter(|r| r.reader == "keyspend" && r.note.is_some())
        .collect();
    if rows.is_empty() {
        return Vec::new();
    }
    crate::keyspend::refresh_if_sources(root, s, &cat, now);
    let record = match load_keyspend(root, &s.text("planner.keyspend_record")) {
        Ok(rec) => rec,
        Err(why) => return vec![format!("UNKNOWN: the key spend meter did not read ({why})")],
    };
    let sample_s = s.number("bones.key429.sample_s").unwrap_or(3600.0);
    let (got, why) = keyspend_readings(&rows, record.as_ref(), now, sample_s);
    if got.is_empty() {
        let why = why.unwrap_or_else(|| "no key spend reading".into());
        return rows
            .iter()
            .map(|r| meter_word(&unknown_reading(r, now, why.clone()), now))
            .collect();
    }
    got.iter()
        .flat_map(|(account, ms)| {
            ms.iter()
                .map(move |m| format!("{account}: {}", meter_word(m, now)))
        })
        .collect()
}

/// Binding keyspend allowance rooms for the board (gen3 `capacity.allowance_rooms`).
pub(crate) fn keyspend_allowance_rooms(root: &Path, s: &Settings, now: f64) -> Vec<Value> {
    let Ok(cat) = catalog_text(root, s).and_then(|t| MeterCatalog::from_json(&t)) else { return Vec::new() };
    crate::keyspend::refresh_if_sources(root, s, &cat, now);
    let record = load_keyspend(root, &s.text("planner.keyspend_record")).ok().flatten();
    let max_age_s = 3.0 * s.number("bones.key429.sample_s").unwrap_or(60.0);
    crate::keyspend::allowance_rooms(&cat, record.as_ref(), now, max_age_s)
}

/// One meter as a `fleet creds` text line (gen3 `meters.meter_word`).
pub fn meter_word(m: &Value, now: f64) -> String {
    let name = m["name"].as_str().unwrap_or("?");
    let probe = m["next_probe_at"].as_f64().map_or(String::new(), |p| {
        format!(
            "; next probe {}",
            if p <= now {
                "due now".to_string()
            } else {
                format!("in {}", span(p - now))
            }
        )
    });
    if let Some(note) = m["note"].as_str() {
        let detail = if m["state"] != "READ" {
            format!("UNKNOWN ({})", m["why"].as_str().unwrap_or(""))
        } else {
            format!(
                "{}; read {}{}",
                m["observation"].as_str().unwrap_or(""),
                m["age_s"]
                    .as_f64()
                    .map_or("at an unknown time".into(), |a| format!("{} ago", span(a))),
                if m["stale"].as_bool().unwrap_or(false) {
                    " (STALE)"
                } else {
                    ""
                }
            )
        };
        return format!("{name}: {note}; {detail}{probe}");
    }
    if m["state"] != "READ" {
        return format!("{name} UNKNOWN ({}){probe}", m["why"].as_str().unwrap_or(""));
    }
    format!(
        "{name} {}% used, {}, read {} ago from {}{}{probe}",
        m["used_pct"]
            .as_f64()
            .map_or(0.0, |u| (u * 10.0).round() / 10.0),
        reset_word(m["reset_at"].as_f64(), now),
        m["age_s"]
            .as_f64()
            .map_or("at an unknown time".into(), span),
        m["source"].as_str().unwrap_or("?"),
        if m["stale"].as_bool().unwrap_or(false) {
            " (STALE)"
        } else {
            ""
        },
    )
}

/// `reset passed 2026-12-03T00:00:00Z`, `resets 2026-12-04T00:00:00Z (in 3h12m)`, or `reset UNKNOWN`
/// (gen3 `meters._reset`).
fn reset_word(at: Option<f64>, now: f64) -> String {
    let Some(at) = at else {
        return "reset UNKNOWN".into();
    };
    let left = at - now;
    if left <= 0.0 {
        format!("reset passed {}", stamp(at))
    } else {
        format!("resets {} (in {})", stamp(at), span(left))
    }
}

/// A pool's verdict as a text line (gen3 `meters.can_word`).
fn can_word(pool: &str, c: &Value, now: f64) -> String {
    match c["can"].as_bool() {
        Some(true) => format!("{pool}: can work"),
        Some(false) => format!(
            "{pool}: can NOT work until {} ({})",
            c["until"].as_f64().map_or("UNKNOWN".into(), |u| format!(
                "{}, in {}",
                stamp(u),
                span((u - now).max(0.0))
            )),
            c["why"].as_str().unwrap_or("")
        ),
        None => format!(
            "{pool}: can work UNKNOWN ({})",
            c["why"].as_str().unwrap_or("")
        ),
    }
}

/// The `fleet creds` provider meters section (gen3 `meters.lines`): one block per provider, one line per account meter,
/// then its can-work per pool.
pub fn lines(providers: &[Value], now: f64) -> Vec<String> {
    let mut out = vec![
        "provider meters (meters.json; each declared meter's level, reset, age and source, or UNKNOWN):".to_string(),
    ];
    for p in providers {
        out.push(match p["why"].as_str() {
            Some(why) if !why.is_empty() => {
                format!("  {}: ({why})", p["provider"].as_str().unwrap_or("?"))
            }
            _ => format!("  {}:", p["provider"].as_str().unwrap_or("?")),
        });
        for a in p["accounts"].as_array().cloned().unwrap_or_default() {
            let name = a["account"].as_str().unwrap_or("(no account read)");
            let verdicts: Vec<String> = a["can_work"]
                .as_object()
                .map(|pools| {
                    pools
                        .iter()
                        .map(|(pool, c)| can_word(pool, c, now))
                        .collect()
                })
                .unwrap_or_default();
            out.push(format!("    {name}: {}", verdicts.join("; ")));
            for m in a["meters"].as_array().cloned().unwrap_or_default() {
                out.push(format!("      {}", meter_word(&m, now)));
            }
        }
    }
    out
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    /// meters.py, keyspend.py, moneyread.py and vendorread.py read their records' `v` with Python's equality.
    #[test]
    fn records_whose_version_is_a_float_one_or_true_are_read() {
        let root = std::env::temp_dir().join(format!("g5metersv1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for v in [json!(1.0), json!(true)] {
            assert!(MeterCatalog::parse(&json!({"v": v, "windows": {}, "meters": []})).is_ok(), "v {v}");
            std::fs::write(root.join("ks.json"), json!({"v": v, "keys": {}}).to_string()).unwrap();
            assert!(load_keyspend(&root, "ks.json").unwrap().is_some(), "v {v}");
            assert!(load_record(&root.join("ks.json"), "the record", 1, |_| Ok(())).unwrap().is_some(), "v {v}");
        }
        assert!(MeterCatalog::parse(&json!({"v": "1", "windows": {}, "meters": []})).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn load_keyspend_refuses_symlink_record() {
        let root = std::env::temp_dir().join(format!("fleet-hardening-meters-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("target.json");
        std::fs::write(&target, json!({"v": 1, "keys": {}}).to_string()).unwrap();
        symlink(&target, root.join("ks.json")).unwrap();

        assert!(load_keyspend(&root, "ks.json").is_err(), "symlink keyspend record must be refused");
        assert!(load_keyspend(&root, "target.json").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// gen3 fleetd/meters.py `_capboard`: the per-minute meters off the key budgets the caller holds.
#[cfg(test)]
mod capboard_reader {
    use super::*;

    #[test]
    fn a_measured_key_budget_reads_each_axis_peak_share_and_an_unmeasured_one_its_why() {
        let cat = MeterCatalog::from_json(SHIPPED_CATALOG).unwrap();
        let rows = cat.declared(Some("morph"), Some("capboard"), None);
        assert_eq!(rows.iter().map(|r| r.field.as_str()).collect::<Vec<_>>(), ["in_uncached", "out_total"]);
        let now = 1_800_000_030.0;
        let budgets = json!({"why": null, "pools": [
            {"credentials": ["beef0001"], "upstream_model": "dsv4", "seats": ["m1"], "axes": {"state": "measured", "through": 1_800_000_000.0,
             "card": "providers/morph/config.json limits.per_minute.dsv4", "limits_why": null,
             "uncached_input": {"peak_share": 0.4234}, "output": {"peak_share": null}}},
            {"credentials": ["beef0002"], "upstream_model": "dsv4", "seats": ["m2"], "axes": {"state": "UNKNOWN", "why": "the meter has no full read"}},
            {"credentials": ["beef0003"], "upstream_model": "glm", "seats": ["z1"], "axes": {"state": "measured"}},
        ]});
        let providers = BTreeMap::from([("m1".to_owned(), "morph".to_owned()), ("m2".to_owned(), "morph".to_owned()), ("z1".to_owned(), "zai".to_owned())]);
        let held = Held { budgets: Some(budgets), providers, ..Held::default() };
        let (got, why) = capboard_readings(&rows, &held, now, &Settings::empty());
        assert_eq!(why, None);
        assert_eq!(got.keys().map(String::as_str).collect::<Vec<_>>(), ["beef0001/dsv4", "beef0002/dsv4"], "a zai key is no morph meter");
        let m = &got["beef0001/dsv4"];
        assert_eq!((m[0]["state"].as_str(), m[0]["used_pct"].as_f64(), m[0]["reset_at"].as_f64()), (Some("READ"), Some(42.3), Some(1_800_000_060.0)));
        assert_eq!(m[0]["source"], "capboard (providers/morph/config.json limits.per_minute.dsv4)");
        assert_eq!((m[1]["state"].as_str(), m[1]["why"].as_str()), (Some("UNKNOWN"), Some("capboard states no output limit")));
        assert!(got["beef0002/dsv4"].iter().all(|m| m["state"] == "UNKNOWN" && m["why"] == "the meter has no full read"));
        let unread = Held { seats_why: Some("the seat register did not read (x)".into()), ..Held::default() };
        assert_eq!(capboard_readings(&rows, &unread, now, &Settings::empty()).1.as_deref(), Some("the seat register did not read (x)"));
    }

    /// divergence duty10-capboard-seats-from-register: a register seat that never joined the chat roster names its key
    /// budget's provider, so its per-minute meter reads (gen3 took the providers from the roster's rows: no account).
    #[test]
    fn a_register_seat_off_the_chat_roster_names_its_budgets_provider() {
        let root = std::env::temp_dir().join(format!("gen5-capboard-register-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        std::fs::write(root.join("seats/s9.json"), serde_json::to_string(&json!({"v": 1, "seat": "s9", "provider": "morph",
            "upstream_model": "dsv4", "harness": "claude-proxy"})).unwrap()).unwrap();
        let s = Settings::load(&root).unwrap();
        let register = crate::capacity::read_register_with_gen5(&root, &s).unwrap();
        let (_seats, providers) = crate::creds::register_seats(&register);
        let _ = std::fs::remove_dir_all(&root);
        let now = 1_800_000_030.0;
        let budgets = json!({"why": null, "pools": [{"credentials": ["beef0009"], "upstream_model": "dsv4", "seats": ["s9"],
            "axes": {"state": "measured", "through": now - 30.0, "uncached_input": {"peak_share": 0.5}, "output": {"peak_share": 0.25}}}]});
        let cat = MeterCatalog::from_json(SHIPPED_CATALOG).unwrap();
        let rows = cat.declared(Some("morph"), Some("capboard"), None);
        let held = Held { budgets: Some(budgets), providers, ..Held::default() };
        let (got, why) = capboard_readings(&rows, &held, now, &Settings::empty());
        assert_eq!((got.keys().map(String::as_str).collect::<Vec<_>>(), why), (vec!["beef0009/dsv4"], None));
    }
}
