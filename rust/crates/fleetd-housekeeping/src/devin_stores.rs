//! 1. Past the bar (`devin.stores.alarm_gb` or `devin.stores.dead_alarm`) ONE line goes to the store's seat lead
//!    once per episode. `devin.stores.notify` off keeps the count and drops the lead line.
//! 2. **Monthly clean with verified copy** (`devin.stores.clean_every_days`, default 30; `0` = off): once a month
//!    per store, list conversations that are BOTH unnamed by any live or archived seat record AND untouched for at
//!    least `devin.stores.clean_idle_days` (default 30) days; if any exist, copy the store to a non-overwriting
//!    dated folder under `/work/<uid>/backups/devin-sessions`, verify the copy byte-for-byte and via SQLite
//!    integrity + full row snapshot, verify no writer has the store open (deferring cleanly if busy — never
//!    stopping any agent), re-list inside `BEGIN IMMEDIATE` (must match exactly), delete in one transaction,
//!    compare every kept row against the checked copy before `COMMIT`, run `PRAGMA quick_check`, and `VACUUM` + WAL
//!    truncate to give space back. Only when something was deleted, push one path-free line to the owner through
//!    `fleetd_actuators::notify_cli::owner_push` (handed in by the front, [`OwnerPushDoor`]). - At the start of
//!    each `apply` pass, any `PAUSED` state left by a dead `fleetd` PID is auto-recovered if the store passes
//!    `quick_check`, every kept row matches the checked copy, and either all dead IDs remain (rolled back) or all
//!    are gone (committed); anything else stays shut (`0400`) and alerts both seats loudly. - After an unfinished
//!    run that made a backup copy, retries back off 24h and cap at 3 unfinished copies in 30d. - On any failed
//!    check, alerts `fleet-devin-demowb` and `fleet-demorc-expert` truthfully (distinguishing pre-COMMIT from
//!    post-COMMIT and whether the store remains shut). No backup copy is ever removed.

use crate::devin_clean::{self, CleanFailure, CleanOutcome, RecoveryOutcome};
pub use crate::devin_clean::{CleanEnv, OwnerPushDoor};
use crate::settings::Settings;
use fleetd_seats::devincensus::{self, StoreCount};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STEP: &str = "devin-stores";
/// Days a session may sit unnamed before the daily count calls it dead (the recheck's `IDLE_DAYS = 7.0`).
pub const IDLE_DAYS: &str = "devin.stores.idle_days";
/// Seconds between daily counts; a pass inside the window reports the last count's numbers.
pub const COUNT_EVERY_S: &str = "devin.stores.count_every_s";
/// The size bar, decimal GB of `sessions.db` + `-wal` + `-shm`, that makes a store "time to clean".
pub const ALARM_GB: &str = "devin.stores.alarm_gb";
/// The dead-conversation bar that makes a store "time to clean".
pub const DEAD_ALARM: &str = "devin.stores.dead_alarm";
/// Off, the count runs and reports but no lead line is posted.
pub const NOTIFY: &str = "devin.stores.notify";
/// Days untouched (and unnamed by any live or archived seat record) before the monthly clean deletes a conversation.
pub const CLEAN_IDLE_DAYS: &str = "devin.stores.clean_idle_days";
/// Days between monthly cleans of each Devin store (`0` turns monthly clean off while keeping the daily count).
pub const CLEAN_EVERY_DAYS: &str = "devin.stores.clean_every_days";

/// Seats paged when any check fails during the monthly clean.
const FAIL_TELL_SEATS: [&str; 2] = ["fleet-devin-demowb", "fleet-demorc-expert"];
/// Decimal bytes in the GB the bar and the lines read.
const GB: f64 = 1_000_000_000.0;
/// Seconds in a day.
const DAY_S: f64 = 86_400.0;
/// Dead ids a persisted store doc carries (the line names the count; the rest stay in the store).
const DEAD_IDS_KEPT: usize = 12;
/// Minimum seconds between repeating an identical monthly-clean failure alert to chat.
const FAIL_DEDUP_S: f64 = 86_400.0;
/// Minimum wait before retrying after an unfinished run that already wrote a backup copy on disk.
const UNFINISHED_BACKOFF_S: f64 = 86_400.0;
/// Window for counting unfinished backup copies (one month).
const UNFINISHED_WINDOW_S: f64 = 30.0 * 86_400.0;
/// Maximum unfinished backup copies allowed per store in a 30-day window before stopping retries and alerting.
const MAX_UNFINISHED_COPIES: usize = 3;

/// One pass's outcome: `lines` always say the count (fresh or carried) and any monthly clean action; `acts` records
/// lead lines posted and stores cleaned; `errors` counts failed reads or failed clean checks; `doc` is the
/// `devin_stores` extra the pass record carries.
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

/// Owner push wording without file paths.
fn format_owner_push(deleted: usize, before_bytes: u64, after_bytes: u64) -> String {
    let word = if deleted == 1 { "conversation" } else { "conversations" };
    let freed_gb = before_bytes.saturating_sub(after_bytes) as f64 / GB;
    format!("Monthly Devin clean-up: {deleted} old {word} gone, {freed_gb:.1} GB free again. A checked copy is kept.")
}

/// The store doc one count persists, keyed by its normalized path; `told` is the episode's tell mark or Null.
fn store_doc(c: &StoreCount, idle_days: f64, told: Option<&Value>) -> Value {
    let claims: Vec<&str> = c.claims.iter().map(|cl| cl.seat.as_str()).collect();
    json!({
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

/// One store's line from its persisted doc, fresh or carried.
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

/// `fleet gc --status`'s rendering of a carried `devin_stores` doc: one line a store, next count, and monthly clean state.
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
    if let Some(cleans) = doc.get("clean").and_then(Value::as_object) {
        let mut keys: Vec<&String> = cleans.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(c) = cleans.get(key).and_then(Value::as_object) {
                let status = c.get("status").and_then(Value::as_str).unwrap_or("unknown");
                let cleaned_at = c.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                let age_d = if cleaned_at > 0.0 { format!("{:.1}d ago", ((now - cleaned_at) / DAY_S).max(0.0)) } else { "never".to_owned() };
                let deleted = c.get("deleted").and_then(Value::as_u64).unwrap_or(0);
                out.push(format!("    devin clean {key}: {status} ({deleted} deleted, last {age_d})"));
            }
        }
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

fn prev_clean_map(prev: Option<&Value>) -> Map<String, Value> {
    prev.and_then(|d| d.get("clean"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn store_clean_due(clean_map: &Map<String, Value>, key: &str, now: f64, clean_every_s: f64) -> bool {
    let last_at = clean_map
        .get(key)
        .and_then(|v| v.get("at"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    last_at <= 0.0 || now - last_at >= clean_every_s
}

fn any_store_clean_due(prev: Option<&Value>, now: f64, clean_every_s: f64) -> bool {
    let clean_map = prev_clean_map(prev);
    let Some(stores) = prev.and_then(|d| d.get("stores")).and_then(Value::as_object) else {
        return true;
    };
    if stores.is_empty() {
        return true;
    }
    stores.keys().any(|k| store_clean_due(&clean_map, k, now, clean_every_s))
}

fn recent_unfinished_copies(clean_map: &Map<String, Value>, key: &str, now: f64) -> Vec<f64> {
    let mut times: Vec<f64> = clean_map
        .get(key)
        .and_then(|v| v.get("unfinished_copies"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .filter(|t| t.is_finite() && *t <= now && now - *t < UNFINISHED_WINDOW_S)
        .collect();
    times.sort_by(f64::total_cmp);
    times
}

fn record_unfinished_copy(clean_map: &mut Map<String, Value>, key: &str, now: f64) -> usize {
    let mut times = recent_unfinished_copies(clean_map, key, now);
    times.push(now);
    let mut rec = clean_map
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    rec.insert("unfinished_copies".into(), json!(times));
    let count = times.len();
    clean_map.insert(key.to_owned(), Value::Object(rec));
    count
}

fn known_store_paths_from_prev(prev: Option<&Value>) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    if let Some(stores) = prev.and_then(|d| d.get("stores")).and_then(Value::as_object) {
        for (key, doc) in stores {
            if let Some(p) = doc.get("path").and_then(Value::as_str) {
                out.insert(key.clone(), PathBuf::from(p));
            }
        }
    }
    out
}

/// One step run with explicit monthly-clean environment (`CleanEnv::live` in `gc_loop`, temp fixture env in tests).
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
    clean_env: &CleanEnv,
) -> Got {
    let mut got = Got::default();
    let idle_days = settings.number(IDLE_DAYS);
    let every_s = settings.int(COUNT_EVERY_S).max(60) as f64;
    let alarm_gb = settings.number(ALARM_GB);
    let dead_alarm = settings.int(DEAD_ALARM).max(0);
    let notify = settings.bool(NOTIFY);
    let clean_every_days = settings.int(CLEAN_EVERY_DAYS);
    let clean_every_s = if clean_every_days > 0 { clean_every_days as f64 * DAY_S } else { 0.0 };
    let clean_idle_days = settings.number(CLEAN_IDLE_DAYS);

    if !idle_days.is_finite() || idle_days <= 0.0 {
        got.errors += 1;
        got.lines.push(format!("{STEP}: {IDLE_DAYS} = {idle_days} is not a positive number of days; nothing counted"));
        got.doc = prev.cloned().unwrap_or(Value::Null);
        return got;
    }

    let mut clean_map = prev_clean_map(prev);

    // A pass inside the daily count window reports the last count and recounts nothing — unless it is a look (`!apply`).
    // Always run dead-PID PAUSED recovery on `apply`, and run monthly clean if due (e.g. after a busy defer).
    let counted_at = prev.and_then(|d| d.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    if apply && counted_at > 0.0 && now - counted_at < every_s {
        let mut carried = prev.cloned().unwrap_or(Value::Null);
        if let Some(stores) = carried.get("stores").and_then(Value::as_object) {
            for doc in stores.values().filter_map(Value::as_object) {
                got.lines.push(store_line(doc, counted_at, now));
            }
        }
        got.lines.push(format!("{STEP}: next count in {:.1}h", (every_s - (now - counted_at)) / 3600.0));

        // Recover any dead-PID PAUSED store left by a prior restart even inside the daily count window.
        let prev_paths = known_store_paths_from_prev(prev);
        let recovered = recover_all_paused(&prev_paths, settings, clean_idle_days, now, post, clean_env, &mut clean_map, &mut got);

        if clean_every_s > 0.0 && any_store_clean_due(prev, now, clean_every_s) {
            match devincensus::census(seats_dir, archive_dir, idle_days, now) {
                Ok(counts) => {
                    let store_paths: BTreeMap<String, PathBuf> = counts
                        .iter()
                        .map(|c| (fleetd_seats::pytext::abs_normpath(&c.path.to_string_lossy()), c.path.clone()))
                        .collect();
                    recover_all_paused(&store_paths, settings, clean_idle_days, now, post, clean_env, &mut clean_map, &mut got);
                    run_monthly_clean(
                        &store_paths,
                        seats_dir,
                        archive_dir,
                        settings,
                        clean_idle_days,
                        clean_every_s,
                        now,
                        post,
                        clean_env,
                        &mut clean_map,
                        &mut got,
                    );
                }
                Err(why) => {
                    got.errors += 1;
                    got.lines.push(format!("{STEP}: monthly clean aborted (UNKNOWN): {why}; nothing deleted"));
                    let fail = CleanFailure::pre_copy("list", why);
                    tell_clean_failure(settings, "estate", &fail, now, post, &mut clean_map, &mut got);
                }
            }
        }
        if (recovered || !clean_map.is_empty()) && carried.is_object() {
            carried.as_object_mut().unwrap().insert("clean".into(), Value::Object(clean_map));
        }
        got.doc = carried;
        return got;
    }

    let counts = match devincensus::census(seats_dir, archive_dir, idle_days, now) {
        Ok(counts) => counts,
        Err(why) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: the count did not read: {why}"));
            if apply && clean_every_s > 0.0 && any_store_clean_due(prev, now, clean_every_s) {
                let fail = CleanFailure::pre_copy("list", why);
                tell_clean_failure(settings, "estate", &fail, now, post, &mut clean_map, &mut got);
            }
            // The old doc carries forward so the cadence and the told marks are not lost to one bad read.
            got.doc = prev.cloned().unwrap_or(Value::Null);
            return got;
        }
    };

    let prev_stores = prev.and_then(|d| d.get("stores")).and_then(Value::as_object);
    let mut stores = Map::new();
    let mut store_paths: BTreeMap<String, PathBuf> = BTreeMap::new();
    for c in &counts {
        let key = fleetd_seats::pytext::abs_normpath(&c.path.to_string_lossy());
        store_paths.insert(key.clone(), c.path.clone());
        let prev_doc = prev_stores.and_then(|m| m.get(&key));
        let over = gb(c.bytes) >= alarm_gb || c.dead as i64 >= dead_alarm;
        // Once per episode: a store under the bar clears its mark; over the bar it keeps the first tell's.
        let told = if over { prev_doc.and_then(|d| d.get("told")).filter(|t| !t.is_null()).cloned() } else { None };
        let mut doc = store_doc(c, idle_days, told.as_ref());
        if apply && notify && over && told.is_none() && tell(global, chat_dir, c, idle_days, alarm_gb, dead_alarm, settings, now, post, &mut got) {
            doc.as_object_mut().unwrap().insert(
                "told".into(),
                json!({"at": now, "dead": c.dead, "gb": gb(c.bytes)}),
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

    // At the start of every `apply` pass, auto-recover any PAUSED state left by a dead fleetd PID (even if clean_every_days == 0).
    let mut changed_any = if apply {
        recover_all_paused(&store_paths, settings, clean_idle_days, now, post, clean_env, &mut clean_map, &mut got)
    } else {
        false
    };

    if apply && clean_every_s > 0.0 {
        let cleaned_any = run_monthly_clean(
            &store_paths,
            seats_dir,
            archive_dir,
            settings,
            clean_idle_days,
            clean_every_s,
            now,
            post,
            clean_env,
            &mut clean_map,
            &mut got,
        );
        changed_any |= cleaned_any;
    }

    // Refresh persisted store docs after recovery/clean so `--status` reflects the updated store right away.
    if changed_any {
        if let Ok(fresh) = devincensus::census(seats_dir, archive_dir, idle_days, now) {
            for c in &fresh {
                let key = fleetd_seats::pytext::abs_normpath(&c.path.to_string_lossy());
                let over = gb(c.bytes) >= alarm_gb || c.dead as i64 >= dead_alarm;
                let prev_told = stores.get(&key).and_then(|d| d.get("told")).filter(|t| !t.is_null()).cloned();
                let told = if over { prev_told } else { None };
                stores.insert(key, store_doc(c, idle_days, told.as_ref()));
            }
        }
    }

    let mut doc = json!({
        "v": 1,
        "at": now,
        "every_s": every_s,
        "idle_days": idle_days,
        "stores": Value::Object(stores),
    });
    if !clean_map.is_empty() {
        doc.as_object_mut().unwrap().insert("clean".into(), Value::Object(clean_map));
    }
    got.doc = doc;
    got
}

/// Auto-recover any dead-PID `PAUSED` state for every known store at the start of a pass.
#[allow(clippy::too_many_arguments)]
fn recover_all_paused(
    store_paths: &BTreeMap<String, PathBuf>,
    settings: &Settings,
    clean_idle_days: f64,
    now: f64,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
    clean_env: &CleanEnv,
    clean_map: &mut Map<String, Value>,
    got: &mut Got,
) -> bool {
    let mut changed = false;
    for (key, store_path) in store_paths {
        match devin_clean::recover_paused(store_path, now, clean_env) {
            Ok(RecoveryOutcome::None) => {}
            Ok(RecoveryOutcome::RecoveredRolledBack { backup_dir, line }) => {
                record_unfinished_copy(clean_map, key, now);
                got.lines.push(line);
                got.acts.push((
                    store_path.to_string_lossy().into_owned(),
                    format!("recovered dead-PID PAUSED state (rolled back; backup in {})", backup_dir.display()),
                ));
            }
            Ok(RecoveryOutcome::RecoveredCommitted {
                backup_dir,
                deleted,
                kept,
                before_bytes,
                after_bytes,
                line,
            }) => {
                changed = true;
                let owner_line = format_owner_push(deleted, before_bytes, after_bytes);
                let pushed = if deleted > 0 {
                    (clean_env.owner_push)(&owner_line, "Devin store cleaned", &store_path.to_string_lossy())
                } else {
                    false
                };
                clean_map.insert(
                    key.clone(),
                    json!({
                        "at": now,
                        "status": "cleaned",
                        "deleted": deleted,
                        "kept": kept,
                        "before_bytes": before_bytes,
                        "after_bytes": after_bytes,
                        "backup": backup_dir.to_string_lossy(),
                        "owner_pushed": pushed,
                        "idle_days": clean_idle_days,
                    }),
                );
                got.lines.push(line);
                got.acts.push((
                    store_path.to_string_lossy().into_owned(),
                    format!("recovered dead-PID PAUSED state (committed: {deleted} deleted)"),
                ));
            }
            Err(fail) => {
                got.errors += 1;
                got.lines.push(format!(
                    "{STEP}: dead-PID recovery for {} FAILED at {}: {} (store shut: {})",
                    store_path.display(),
                    fail.stage,
                    fail.why,
                    fail.store_shut
                ));
                tell_clean_failure(settings, key, &fail, now, post, clean_map, got);
            }
        }
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn run_monthly_clean(
    store_paths: &BTreeMap<String, PathBuf>,
    seats_dir: &Path,
    archive_dir: &Path,
    settings: &Settings,
    clean_idle_days: f64,
    clean_every_s: f64,
    now: f64,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
    clean_env: &CleanEnv,
    clean_map: &mut Map<String, Value>,
    got: &mut Got,
) -> bool {
    if let Some(why) = settings.broken() {
        let detail = format!("settings.json is broken ({why})");
        got.errors += 1;
        got.lines.push(format!("{STEP}: monthly clean refused (UNKNOWN): {detail}; nothing deleted"));
        let fail = CleanFailure::pre_copy("settings", detail);
        tell_clean_failure(settings, "estate", &fail, now, post, clean_map, got);
        return false;
    }
    if !clean_idle_days.is_finite() || clean_idle_days <= 0.0 {
        let detail = format!("{CLEAN_IDLE_DAYS} = {clean_idle_days} is not a positive number of days");
        got.errors += 1;
        got.lines.push(format!("{STEP}: monthly clean refused: {detail}; nothing deleted"));
        let fail = CleanFailure::pre_copy("settings", detail);
        tell_clean_failure(settings, "estate", &fail, now, post, clean_map, got);
        return false;
    }

    let mut cleaned_any = false;
    for (key, store_path) in store_paths {
        if !store_clean_due(clean_map, key, now, clean_every_s) {
            continue;
        }

        // Unfinished-copy backoff (24h) and 3-per-month cap so disk is never filled by repeated copies.
        let recent = recent_unfinished_copies(clean_map, key, now);
        if recent.len() >= MAX_UNFINISHED_COPIES {
            let mut rec = clean_map.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
            let already_told = rec
                .get("cap_told_at")
                .and_then(Value::as_f64)
                .is_some_and(|t| now - t < UNFINISHED_WINDOW_S);
            rec.insert("status".into(), json!("capped-unfinished-copies"));
            rec.insert("unfinished_copies".into(), json!(recent));
            got.lines.push(format!(
                "{STEP}: monthly clean {} stopped after {} unfinished backup copies in 30d; no more copies this month",
                store_path.display(),
                recent.len()
            ));
            if !already_told {
                let room = settings.text("gcloop.room");
                let mentions = fail_mentions();
                let in_window = |field: &str| {
                    rec.get(field)
                        .and_then(Value::as_f64)
                        .is_some_and(|t| t <= now && now - t < UNFINISHED_WINDOW_S)
                };
                let committed = rec
                    .get("committed_deleted")
                    .and_then(Value::as_u64)
                    .filter(|_| rec.get("last_committed_at").is_none() || in_window("last_committed_at"));
                let shut = rec.get("store_shut").and_then(Value::as_bool).unwrap_or(false);
                let had_unverified = shut || in_window("unverified_shut_at");
                let tail = match (committed, had_unverified, shut) {
                    (Some(n), _, true) => {
                        let phrase = if n == 1 { "1 conversation was deleted".to_owned() } else { format!("{n} conversations were deleted") };
                        format!("An earlier run committed ({phrase}) and left the store shut (mode 0400); see the failure record. No backup was removed.")
                    }
                    (Some(n), _, false) => {
                        let phrase = if n == 1 { "1 conversation was deleted".to_owned() } else { format!("{n} conversations were deleted") };
                        format!("An earlier run committed ({phrase}); see the failure record. No backup was removed.")
                    }
                    (None, _, true) => {
                        "An earlier run left the store shut (mode 0400) with unverified deletion status; see the failure record. No backup was removed.".to_owned()
                    }
                    (None, true, false) => {
                        "An earlier run failed with unverified deletion status; see the failure record. No backup was removed.".to_owned()
                    }
                    (None, false, false) => "Nothing was deleted; no backup was removed.".to_owned(),
                };
                let text = format!(
                    "{mentions} {STEP}: monthly clean of {key} stopped after {MAX_UNFINISHED_COPIES} unfinished backup copies in 30 days; no more copies will be made this month until inspected. {tail}"
                );
                if post(&room, &text).is_ok() {
                    rec.insert("cap_told_at".into(), json!(now));
                    got.acts.push((key.clone(), format!("told {mentions}: stopped after {MAX_UNFINISHED_COPIES} unfinished copies")));
                }
            }
            clean_map.insert(key.clone(), Value::Object(rec));
            continue;
        }
        if let Some(&last) = recent.last() {
            if now - last < UNFINISHED_BACKOFF_S {
                let wait_h = (UNFINISHED_BACKOFF_S - (now - last)) / 3600.0;
                got.lines.push(format!(
                    "{STEP}: monthly clean {} waiting after unfinished backup copy (next retry in {wait_h:.1}h; {}/{MAX_UNFINISHED_COPIES} this month)",
                    store_path.display(),
                    recent.len()
                ));
                continue;
            }
        }

        match devin_clean::clean_store(store_path, seats_dir, archive_dir, clean_idle_days, now, clean_env) {
            Ok(CleanOutcome::NoneDue { conversations, named }) => {
                clean_map.insert(
                    key.clone(),
                    json!({
                        "at": now,
                        "status": "none-due",
                        "deleted": 0,
                        "conversations": conversations,
                        "named": named,
                        "idle_days": clean_idle_days,
                    }),
                );
                got.lines.push(format!(
                    "{STEP}: monthly clean {}: 0 dead (unnamed, idle >= {:.0}d); nothing deleted",
                    store_path.display(),
                    clean_idle_days
                ));
            }
            Ok(CleanOutcome::Busy { holders, dead_count, made_copy, backup_dir }) => {
                // Keep prior `at` so a later pass retries once Devin pauses. Never stop any agent.
                if made_copy {
                    record_unfinished_copy(clean_map, key, now);
                }
                let mut rec = clean_map
                    .get(key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                rec.insert("status".into(), json!("deferred-busy"));
                rec.insert("deferred_at".into(), json!(now));
                rec.insert("deferred_by".into(), json!(holders));
                rec.insert("waiting_dead".into(), json!(dead_count));
                if let Some(bk) = backup_dir {
                    rec.insert("last_backup".into(), json!(bk.to_string_lossy()));
                }
                clean_map.insert(key.clone(), Value::Object(rec));
                let suffix = if made_copy { " (copy kept; next retry in 24h)" } else { "; will retry at next pause" };
                got.lines.push(format!(
                    "{STEP}: monthly clean {} deferred ({dead_count} dead waiting): store in use by {}{suffix}",
                    store_path.display(),
                    holders.join(", ")
                ));
            }
            Ok(CleanOutcome::Cleaned(done)) => {
                cleaned_any = true;
                let before_gb = gb(done.before_bytes);
                let after_gb = gb(done.after_bytes);
                let freed_gb = gb(done.before_bytes.saturating_sub(done.after_bytes));
                let owner_line = format_owner_push(done.deleted, done.before_bytes, done.after_bytes);
                let pushed = if done.deleted > 0 {
                    (clean_env.owner_push)(&owner_line, "Devin store cleaned", &store_path.to_string_lossy())
                } else {
                    false
                };
                let status = if done.space_not_reclaimed.is_some() { "cleaned-no-vacuum" } else { "cleaned" };
                let mut rec = json!({
                    "at": now,
                    "status": status,
                    "deleted": done.deleted,
                    "kept": done.kept,
                    "before_bytes": done.before_bytes,
                    "after_bytes": done.after_bytes,
                    "backup": done.backup_dir.to_string_lossy(),
                    "owner_pushed": pushed,
                    "idle_days": clean_idle_days,
                });
                if let Some(why) = &done.space_not_reclaimed {
                    rec.as_object_mut().unwrap().insert("space_not_reclaimed".into(), json!(why));
                    let word = if done.deleted == 1 { "conversation" } else { "conversations" };
                    let note = format!(
                        "{} {word} gone, space not given back this time ({why}); store released, checked copy in {}",
                        done.deleted,
                        done.backup_dir.display()
                    );
                    got.lines.push(format!("{STEP}: monthly clean {}: {note}", store_path.display()));
                    let room = settings.text("gcloop.room");
                    let mentions = fail_mentions();
                    let _ = post(&room, &format!("{mentions} {STEP}: monthly clean of {key}: {note}."));
                } else {
                    let s = if done.deleted == 1 { "" } else { "s" };
                    got.lines.push(format!(
                        "{STEP}: monthly clean {}: deleted {} conversation{s}, {before_gb:.2} GB -> {after_gb:.2} GB (freed {freed_gb:.2} GB); backup in {}",
                        store_path.display(),
                        done.deleted,
                        done.backup_dir.display(),
                    ));
                }
                clean_map.insert(key.clone(), rec);
                got.acts.push((
                    store_path.to_string_lossy().into_owned(),
                    format!("monthly clean: {} deleted, {before_gb:.2} GB -> {after_gb:.2} GB", done.deleted),
                ));
            }
            Err(fail) => {
                got.errors += 1;
                if fail.made_copy {
                    record_unfinished_copy(clean_map, key, now);
                }
                let status_note = match (fail.committed_deleted, fail.store_shut) {
                    (Some(n), true) => format!("{n} deleted, store shut (0400)"),
                    (Some(n), false) => format!("{n} deleted, store released"),
                    (None, true) => "deletion status unverified, store shut (0400)".to_owned(),
                    (None, false) => "nothing deleted".to_owned(),
                };
                got.lines.push(format!(
                    "{STEP}: monthly clean {} FAILED at {}: {}; {status_note}",
                    store_path.display(),
                    fail.stage,
                    fail.why
                ));
                tell_clean_failure(settings, key, &fail, now, post, clean_map, got);
            }
        }
    }
    cleaned_any
}

fn fail_mentions() -> String {
    FAIL_TELL_SEATS.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(" ")
}

/// Tell both `fleet-devin-demowb` and `fleet-demorc-expert` truthfully on any failed monthly-clean check
/// (distinguishing pre-COMMIT vs post-COMMIT and whether the store remains shut).
#[allow(clippy::too_many_arguments)]
fn tell_clean_failure(
    settings: &Settings,
    key: &str,
    fail: &CleanFailure,
    now: f64,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
    clean_map: &mut Map<String, Value>,
    got: &mut Got,
) {
    let mut rec = clean_map
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let same_recent = rec.get("last_error_stage").and_then(Value::as_str) == Some(fail.stage)
        && rec.get("last_error").and_then(Value::as_str) == Some(fail.why.as_str())
        && rec
            .get("last_error_told_at")
            .and_then(Value::as_f64)
            .is_some_and(|t| now - t < FAIL_DEDUP_S);

    rec.insert("status".into(), json!(if fail.store_shut { "failed-shut" } else { "failed" }));
    rec.insert("last_error_stage".into(), json!(fail.stage));
    rec.insert("last_error".into(), json!(fail.why));
    rec.insert("last_error_at".into(), json!(now));
    rec.insert("store_shut".into(), json!(fail.store_shut));
    if let Some(n) = fail.committed_deleted {
        let prev_n = rec
            .get("last_committed_at")
            .and_then(Value::as_f64)
            .filter(|&t| t <= now && now - t < UNFINISHED_WINDOW_S)
            .and_then(|_| rec.get("committed_deleted").and_then(Value::as_u64))
            .unwrap_or(0);
        rec.insert("committed_deleted".into(), json!(prev_n.saturating_add(n as u64)));
        rec.insert("last_committed_at".into(), json!(now));
    } else if fail.store_shut {
        rec.insert("unverified_shut_at".into(), json!(now));
    }
    if let Some(bk) = &fail.backup_dir {
        rec.insert("last_backup".into(), json!(bk.to_string_lossy()));
    }

    if !same_recent {
        let room = settings.text("gcloop.room");
        let mentions = fail_mentions();
        let bk_str = fail
            .backup_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .or_else(|| rec.get("last_backup").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "(none)".to_owned());
        let tail = match (fail.committed_deleted, fail.store_shut) {
            (Some(n), true) => {
                let phrase = if n == 1 { "1 conversation IS deleted".to_owned() } else { format!("{n} conversations ARE deleted") };
                format!("{phrase}, a checked copy is in {bk_str}, the store is shut (mode 0400): Devin agents cannot write until inspected and released.")
            }
            (Some(n), false) => {
                let phrase = if n == 1 { "1 conversation IS deleted".to_owned() } else { format!("{n} conversations ARE deleted") };
                format!("{phrase}, a checked copy is in {bk_str}, and the store was released.")
            }
            (None, true) => {
                format!("Deletion status is unverified, a checked copy is in {bk_str}, the store is shut (mode 0400): Devin agents cannot write until inspected and released.")
            }
            (None, false) => "Nothing was deleted; no backup was removed.".to_owned(),
        };
        let text = format!("{mentions} {STEP}: monthly clean of {key} failed at {}: {}. {tail}", fail.stage, fail.why);
        match post(&room, &text) {
            Ok(()) => {
                rec.insert("last_error_told_at".into(), json!(now));
                got.acts.push((key.to_owned(), format!("told {mentions}: monthly clean failed at {}", fail.stage)));
            }
            Err(post_err) => {
                got.lines.push(format!("{STEP}: failure alert to {mentions} did not post ({post_err})"));
            }
        }
    }
    clean_map.insert(key.to_owned(), Value::Object(rec));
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

#[cfg(test)]
mod proc_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// danger: lost-data: the real procfs writer scanner must flag an O_RDWR writer (and any devin holder) while
    /// allowing read-only fleetd holders that hold sessions.db O_RDONLY alongside WAL sidecars.
    #[test]
    fn find_store_writers_distinguishes_writers_from_readonly_readers() {
        let root = std::env::temp_dir().join(format!("g5-devin-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store_dir = root.join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let db = store_dir.join("sessions.db");
        let wal = store_dir.join("sessions.db-wal");
        std::fs::write(&db, b"db").unwrap();
        std::fs::write(&wal, b"wal").unwrap();
        let db = std::fs::canonicalize(&db).unwrap();
        let wal = std::fs::canonicalize(&wal).unwrap();

        let proc = root.join("proc");
        std::fs::create_dir_all(proc.join("50001/fd")).unwrap();
        std::fs::create_dir_all(proc.join("50001/fdinfo")).unwrap();
        symlink(&db, proc.join("50001/fd/10")).unwrap();
        symlink(&wal, proc.join("50001/fd/11")).unwrap();
        std::fs::write(proc.join("50001/fdinfo/10"), "pos:\t0\nflags:\t02500000\n").unwrap();
        std::fs::write(proc.join("50001/fdinfo/11"), "pos:\t0\nflags:\t02500002\n").unwrap();
        std::fs::write(proc.join("50001/comm"), "fleetd\n").unwrap();

        assert!(devin_clean::find_store_writers(&proc, &db, 99999).unwrap().is_empty());

        std::fs::create_dir_all(proc.join("50002/fd")).unwrap();
        std::fs::create_dir_all(proc.join("50002/fdinfo")).unwrap();
        symlink(&db, proc.join("50002/fd/7")).unwrap();
        std::fs::write(proc.join("50002/fdinfo/7"), "pos:\t0\nflags:\t02500002\n").unwrap();
        std::fs::write(proc.join("50002/comm"), "devin\n").unwrap();

        let writers = devin_clean::find_store_writers(&proc, &db, 99999).unwrap();
        assert_eq!(writers, vec!["50002 (devin)".to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
