//! READ-ONLY, NEVER A DELETE. The count is [`fleetd_seats::devincensus::census`]'s: the recheck script's rule over
//! the same two record dirs, each store opened `mode=ro`. Past the bar — `devin.stores.alarm_gb` or
//! `devin.stores.dead_alarm`, either — ONE line goes to the store's seat lead (the claimants' records through
//! `fleetd_seats::lead::lead_for`, native owner first), once per episode: the store's told mark clears when a count
//! reads it under the bar, so a store that stays over is never re-paged and one that was cleaned and grew back is.
//! `devin.stores.notify` off keeps the count and drops the line.
//!
//! CADENCE. The count itself is `devin.stores.count_every_s` (a day): a scheduled pass inside the window reports
//! the last count's numbers "as of" their stamp and recounts nothing; a dry `fleet gc --step devin-stores` always
//! recounts fresh. Counts, told marks and the next-due stamp persist in the step's own record
//! (`fleet gc --status` shows them), so a restart keeps both the cadence and the once-only tell.

use crate::settings::Settings;
use fleetd_seats::devincensus::{self, StoreCount};
use serde_json::{Map, Value};
use std::path::Path;

pub const STEP: &str = "devin-stores";
/// Days a session may sit unnamed before the count calls it dead (the recheck's `IDLE_DAYS = 7.0`).
pub const IDLE_DAYS: &str = "devin.stores.idle_days";
/// Seconds between counts; a pass inside the window reports the last count's numbers.
pub const COUNT_EVERY_S: &str = "devin.stores.count_every_s";
/// The size bar, decimal GB of `sessions.db` + `-wal` + `-shm`, that makes a store "time to clean".
pub const ALARM_GB: &str = "devin.stores.alarm_gb";
/// The dead-conversation bar that makes a store "time to clean".
pub const DEAD_ALARM: &str = "devin.stores.dead_alarm";
/// Off, the count runs and reports but no lead line is posted.
pub const NOTIFY: &str = "devin.stores.notify";
/// Decimal bytes in the GB the bar and the lines read.
const GB: f64 = 1_000_000_000.0;
/// Dead ids a persisted store doc carries (the line names the count; the rest stay in the store).
const DEAD_IDS_KEPT: usize = 12;

/// One pass's outcome: `lines` always say the count (fresh or carried); `acts` is one (store, why) per lead line
/// posted; `errors` counts the reads that failed; `doc` is the `devin_stores` extra the pass record carries.
#[derive(Debug, Default)]
pub struct Got {
    pub lines: Vec<String>,
    pub acts: Vec<(String, String)>,
    pub errors: usize,
    pub doc: Value,
}

fn gb(bytes: u64) -> f64 {
    (bytes as f64 / GB * 100.0).round() / 100.0
}

/// The store doc one count persists, keyed by its normalized path; `told` is the episode's tell mark or Null.
fn store_doc(c: &StoreCount, idle_days: f64, told: Option<&Value>) -> Value {
    let claims: Vec<&str> = c.claims.iter().map(|cl| cl.seat.as_str()).collect();
    serde_json::json!({
        "path": c.path.to_string_lossy(),
        "gb": gb(c.bytes),
        "bytes": c.bytes,
        "conversations": c.conversations,
        "named": c.named,
        "dead": c.dead,
        "dead_ids": c.dead_ids.iter().take(DEAD_IDS_KEPT).cloned().collect::<Vec<_>>(),
        "claims": claims,
        "idle_days": idle_days,
        "told": told.cloned().unwrap_or(Value::Null),
    })
}

/// One store's line from its persisted doc, fresh or carried (`age_word` says which; `counted_at` its stamp).
fn store_line(doc: &Map<String, Value>, counted_at: f64, now: f64) -> String {
    let u = |k: &str| doc.get(k).and_then(Value::as_u64).unwrap_or(0);
    let f = |k: &str| doc.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let idle = doc.get("idle_days").and_then(Value::as_f64).unwrap_or(7.0);
    let age_h = ((now - counted_at) / 3600.0).max(0.0) as u64;
    format!(
        "{}: {:.2} GB, {} conversations ({} named), {} dead (unnamed, idle >= {:.0}d) — counted {}h ago",
        doc.get("path").and_then(Value::as_str).unwrap_or("?"),
        f("gb"), u("conversations"), u("named"), u("dead"), idle, age_h,
    )
}

/// One fresh count's line for a store.
fn store_line_fresh(c: &StoreCount, idle_days: f64) -> String {
    let claims: Vec<&str> = c.claims.iter().map(|cl| cl.seat.as_str()).collect();
    let by = if claims.is_empty() { String::new() } else { format!(" (claimed by {})", claims.join(", ")) };
    format!(
        "{STEP}: {}{by}: {:.2} GB, {} conversations ({} named), {} dead (unnamed, idle >= {:.0}d)",
        c.path.to_string_lossy(),
        gb(c.bytes),
        c.conversations,
        c.named,
        c.dead,
        idle_days,
    )
}

/// `fleet gc --status`'s rendering of a carried `devin_stores` doc: one line a store, then when the next count is.
pub fn status_lines(doc: &Value, now: f64) -> Vec<String> {
    let at = doc.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let mut out: Vec<String> = doc
        .get("stores")
        .and_then(Value::as_object)
        .map(|stores| {
            let mut rows: Vec<&Map<String, Value>> = stores.values().filter_map(Value::as_object).collect();
            rows.sort_by_key(|d| d.get("path").and_then(Value::as_str).unwrap_or_default().to_owned());
            rows.into_iter().map(|d| format!("    devin {}", store_line(d, at, now))).collect()
        })
        .unwrap_or_default();
    let every = doc.get("every_s").and_then(Value::as_f64).unwrap_or(0.0);
    if at > 0.0 && every > 0.0 {
        out.push(format!("    devin next count in {:.1}h", (every - (now - at)).max(0.0) / 3600.0));
    }
    out
}

/// The lead a store's line goes to: the claimants' records (native owner first), each through `lead_for`'s order.
fn store_lead(global: &Path, chat_dir: Option<&Path>, claims: &[fleetd_seats::devincensus::Claim], settings: &Settings, now: f64) -> Option<String> {
    let setting = |key: &str| {
        let v = settings.value(key);
        (!v.is_null()).then_some(v)
    };
    claims.iter().find_map(|c| fleetd_seats::lead::lead_for(global, chat_dir, &c.record, &setting, now))
}

/// One step run. `prev` is the step record's carried `devin_stores` doc (its `at` stamp paces recounts, its per-store
/// `told` marks dedup the lead lines); `apply` persists the new doc and posts — a dry look recounts but writes and
/// tells nothing.
#[allow(clippy::too_many_arguments)]
pub fn run(
    global: &Path,
    seats_dir: &Path,
    archive_dir: &Path,
    chat_dir: Option<&Path>,
    settings: &Settings,
    now: f64,
    apply: bool,
    prev: Option<&Value>,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Got {
    let mut got = Got::default();
    let idle_days = settings.number(IDLE_DAYS);
    let every_s = settings.int(COUNT_EVERY_S).max(60) as f64;
    let alarm_gb = settings.number(ALARM_GB);
    let dead_alarm = settings.int(DEAD_ALARM).max(0);
    let notify = settings.bool(NOTIFY);
    if !idle_days.is_finite() || idle_days <= 0.0 {
        got.errors += 1;
        got.lines.push(format!("{STEP}: {IDLE_DAYS} = {idle_days} is not a positive number of days; nothing counted"));
        got.doc = prev.cloned().unwrap_or(Value::Null);
        return got;
    }
    // A pass inside the count window reports the last count and recounts nothing — unless it is a look (`!apply`).
    let counted_at = prev.and_then(|d| d.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    if apply && counted_at > 0.0 && now - counted_at < every_s {
        if let Some(stores) = prev.and_then(|d| d.get("stores")).and_then(Value::as_object) {
            for doc in stores.values().filter_map(Value::as_object) {
                got.lines.push(store_line(doc, counted_at, now));
            }
        }
        got.doc = prev.cloned().unwrap_or(Value::Null);
        got.lines.push(format!("{STEP}: next count in {:.1}h", (every_s - (now - counted_at)) / 3600.0));
        return got;
    }
    let counts = match devincensus::census(seats_dir, archive_dir, idle_days, now) {
        Ok(counts) => counts,
        Err(why) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: the count did not read: {why}"));
            // The old doc carries forward so the cadence and the told marks are not lost to one bad read.
            got.doc = prev.cloned().unwrap_or(Value::Null);
            return got;
        }
    };
    let prev_stores = prev.and_then(|d| d.get("stores")).and_then(Value::as_object);
    let mut stores = Map::new();
    for c in &counts {
        let key = fleetd_seats::pytext::abs_normpath(&c.path.to_string_lossy());
        let prev_doc = prev_stores.and_then(|m| m.get(&key));
        let over = gb(c.bytes) >= alarm_gb || c.dead as i64 >= dead_alarm;
        // Once per episode: a store under the bar clears its mark; over the bar it keeps the first tell's.
        let told = if over { prev_doc.and_then(|d| d.get("told")).filter(|t| !t.is_null()).cloned() } else { None };
        let mut doc = store_doc(c, idle_days, told.as_ref());
        if apply && notify && over && told.is_none() && tell(global, chat_dir, c, idle_days, alarm_gb, dead_alarm, settings, now, post, &mut got) {
            doc.as_object_mut().unwrap().insert(
                "told".into(),
                serde_json::json!({"at": now, "dead": c.dead, "gb": gb(c.bytes)}),
            );
        }
        stores.insert(key, doc);
    }
    for c in &counts {
        got.lines.push(store_line_fresh(c, idle_days));
    }
    got.lines.push(format!(
        "{STEP}: {} store{}, {:.2} GB, {} conversations, {} dead; bar {:.1} GB or {} dead",
        counts.len(),
        if counts.len() == 1 { "" } else { "s" },
        counts.iter().map(|c| c.bytes as f64).sum::<f64>() / GB,
        counts.iter().map(|c| c.conversations).sum::<u64>(),
        counts.iter().map(|c| c.dead).sum::<u64>(),
        alarm_gb,
        dead_alarm,
    ));
    got.doc = serde_json::json!({"v": 1, "at": now, "every_s": every_s, "idle_days": idle_days, "stores": Value::Object(stores)});
    got
}

/// The once-per-episode lead line for an over-bar store; true when it posted (the caller stamps the told mark).
#[allow(clippy::too_many_arguments)]
fn tell(
    global: &Path,
    chat_dir: Option<&Path>,
    c: &StoreCount,
    idle_days: f64,
    alarm_gb: f64,
    dead_alarm: i64,
    settings: &Settings,
    now: f64,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
    got: &mut Got,
) -> bool {
    let room = settings.text("gcloop.room");
    let over = if gb(c.bytes) >= alarm_gb { format!("{:.2} GB >= {alarm_gb:.1} GB", gb(c.bytes)) } else { format!("{} dead >= {dead_alarm}", c.dead) };
    let claims: Vec<&str> = c.claims.iter().map(|cl| cl.seat.as_str()).collect();
    let by = if claims.is_empty() { String::new() } else { format!("; claimed by {}", claims.join(", ")) };
    let body = format!(
        "{STEP}: {} is time to clean — {over}; {} conversations, {} dead (unnamed, idle >= {idle_days:.0}d){by}. \
         The count is read-only; cleaning is the claiming seats' own. `fleet gc --step {STEP}` recounts.",
        c.path.to_string_lossy(),
        c.conversations,
        c.dead,
    );
    let (text, who) = match store_lead(global, chat_dir, &c.claims, settings, now) {
        Some(lead) => (format!("@{lead} {body}"), format!("@{lead}")),
        None => (body, "no seat lead resolved".to_owned()),
    };
    match post(&room, &text) {
        Ok(()) => {
            got.acts.push((c.path.to_string_lossy().into_owned(), format!("{who} told: {over}")));
            got.lines.push(format!("{STEP}: {who} told about {}", c.path.to_string_lossy()));
            true
        }
        Err(why) => {
            got.lines.push(format!("{STEP}: the {who} line for {} did not post ({why}); it retries next count", c.path.to_string_lossy()));
            false
        }
    }
}
