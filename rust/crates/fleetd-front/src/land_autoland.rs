//! Reads native meld agreement records (`fleetd_chat::agreement::room_record_with`) verified against
//! each meld room's own epoch lifecycle (`fleetd_chat::meld::meeting::lifecycle`), selects tips whose
//! agreement age is at least `land.ready_max_age_s`, filters out tips already landed, already queued,
//! already answered/refused/withdrawn, already attempted, or matching `land.held_refs`, and queues at
//! most `land.autoland.max_per_pass` oldest tips per pass through the repository's single land queue
//! door (`scripts/land --queue <tip>`).

use fleetd_chat::agreement::{self, MeldBlockRow, TargetContext, MELD_BLOCK_FAMILY};
use fleetd_chat::meld::block as meldblock;
use fleetd_chat::meld::meeting::{self, Norms, Spoken};
use fleetd_chat::rows::read_checked;
use fleetd_chat::store::{ChatStore, STATE_SUBDIR};
use fleetd_infra::child;
use fleetd_infra::fabhome::fab_home;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::{epoch_ts, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_READY_MAX_AGE_S: i64 = 1800;
const DEFAULT_MAX_PER_PASS: usize = 2;
const DEFAULT_EVERY_S: i64 = 120;
const DEFAULT_QUEUE_DOOR: &str = "scripts/land";
const DEFAULT_QUEUE_TIMEOUT_S: u64 = 120;
/// `land.autoland.git_timeout_s`: the wall one git call of a pass (a fetch, ls-remote, or a local read) may run before
/// it reads as failed. One pass is one process, so the value read from settings is held here for every git helper.
const GIT_TIMEOUT_KEY: &str = "land.autoland.git_timeout_s";
const DEFAULT_GIT_TIMEOUT_S: i64 = 30;
static GIT_TIMEOUT_S: AtomicU64 = AtomicU64::new(DEFAULT_GIT_TIMEOUT_S as u64);
const RISKY_PATHS_KEY: &str = "land.read.risky_paths";
const AUTOLAND_SEAT: &str = "auto-land";
const LEDGER_FILE: &str = "autoland-ledger.json";
const RUNS_FILE: &str = "autoland_runs.jsonl";

const USAGE: &str = "usage: fleetd land-door autoland --repo DIR --queue-dir DIR [--remote NAME] \
    [--fab-home DIR] [--state-root DIR] [--chat-dir DIR] [--queue-door PATH] [--now UNIX_S] [--dry-run]";

struct CliArgs {
    repo: PathBuf,
    queue_dir: PathBuf,
    remote: String,
    fab_home: Option<PathBuf>,
    state_root: Option<PathBuf>,
    chat_dir: Option<PathBuf>,
    queue_door_override: Option<PathBuf>,
    now_s: Option<i64>,
    dry_run: bool,
}

#[derive(Debug)]
enum SettingsLoad {
    Enabled(AutolandSettings),
    Disabled(String),
}

#[derive(Debug)]
struct AutolandSettings {
    ready_max_age_s: i64,
    max_per_pass: usize,
    every_s: i64,
    queue_door: PathBuf,
    held_refs: Vec<String>,
    risky_paths: Vec<String>,
    git_timeout_s: u64,
}

#[derive(Debug, Clone)]
struct AgreedCandidate {
    room: String,
    tip: String,
    agreed_at: i64,
    age_s: i64,
    seats: Vec<String>,
}

#[derive(Debug)]
struct Discovery {
    aged: Vec<AgreedCandidate>,
    fresh_count: usize,
    skipped: Vec<Value>,
    errors: Vec<String>,
}

/// CLI entrypoint for `fleetd land-door autoland`.
pub fn cli(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(a) => a,
        Err(why) => {
            eprintln!("fleetd: land-door autoland: {why}\n{USAGE}");
            return 2;
        }
    };
    let now_s = parsed.now_s.unwrap_or_else(now_unix_s);
    let fab_root = parsed
        .fab_home
        .clone()
        .or_else(fab_home)
        .unwrap_or_else(|| default_home_dir().join(".fab"));
    // The front's own state root (`listen::state_root_from_env`: FLEETD_STATE_ROOT, else <FLEET_HOME>/_global/fleetd-front),
    // where the live meld blocks, room rows and agreement.json are; a bare FLEET_HOME holds none of them.
    let roots = match parsed.state_root.clone() {
        Some(root) => Ok((root.clone(), root)),
        None => crate::listen::state_root_from_env().and_then(|r| Ok((r, crate::listen::global_dir_from_env()?))),
    };
    let (state_root, global) = match roots {
        Ok(pair) => pair,
        Err(why) => {
            println!("{}", json!({"status": "error", "why": why, "queued": [], "skipped": [], "errors": [why]}));
            return 1;
        }
    };
    let chat_dir = parsed
        .chat_dir
        .clone()
        .unwrap_or_else(|| state_root.join("chat"));

    let settings = match load_settings(
        &fab_root,
        &parsed.repo,
        parsed.queue_door_override.as_deref(),
        now_s,
    ) {
        Ok(SettingsLoad::Enabled(s)) => s,
        Ok(SettingsLoad::Disabled(why)) => {
            println!("{}", json!({"status": "disabled", "why": why, "queued": [], "skipped": [], "errors": []}));
            return 0;
        }
        Err(why) => {
            let out = json!({"status": "error", "why": why, "queued": [], "skipped": [], "errors": [why]});
            println!("{out}");
            return 1;
        }
    };

    GIT_TIMEOUT_S.store(settings.git_timeout_s, Ordering::Relaxed);
    let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
    let report = run_pass(&parsed, &fab_root, &state_root, &global, &store, &settings, now_s);
    println!("{report}");
    0
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut repo: Option<PathBuf> = None;
    let mut queue_dir: Option<PathBuf> = None;
    let mut remote = "origin".to_owned();
    let mut fab_home_arg: Option<PathBuf> = None;
    let mut state_root: Option<PathBuf> = None;
    let mut chat_dir: Option<PathBuf> = None;
    let mut queue_door_override: Option<PathBuf> = None;
    let mut now_s: Option<i64> = None;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = |idx: &mut usize, name: &str| -> Result<String, String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--repo" => repo = Some(PathBuf::from(next(&mut i, "--repo")?)),
            "--queue-dir" => queue_dir = Some(PathBuf::from(next(&mut i, "--queue-dir")?)),
            "--remote" => remote = next(&mut i, "--remote")?,
            "--fab-home" => fab_home_arg = Some(PathBuf::from(next(&mut i, "--fab-home")?)),
            "--state-root" => state_root = Some(PathBuf::from(next(&mut i, flag)?)),
            "--chat-dir" => chat_dir = Some(PathBuf::from(next(&mut i, "--chat-dir")?)),
            "--queue-door" => queue_door_override = Some(PathBuf::from(next(&mut i, "--queue-door")?)),
            "--now" => {
                let raw = next(&mut i, "--now")?;
                now_s = Some(raw.parse::<i64>().map_err(|_| format!("invalid --now value {raw:?}"))?);
            }
            "--dry-run" => dry_run = true,
            "--json" => {}
            other => return Err(format!("unknown flag {other:?}")),
        }
        i += 1;
    }

    let repo = repo.ok_or_else(|| "--repo is required".to_owned())?;
    let queue_dir = queue_dir.ok_or_else(|| "--queue-dir is required".to_owned())?;
    if remote.is_empty() || remote.starts_with('-') {
        return Err(format!("invalid --remote {remote:?}"));
    }
    Ok(CliArgs {
        repo,
        queue_dir,
        remote,
        fab_home: fab_home_arg,
        state_root,
        chat_dir,
        queue_door_override,
        now_s,
        dry_run,
    })
}

fn now_unix_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn default_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read an effective setting value from a settings.json object, honoring `_settings_until` expiry.
fn effective_setting<'a>(doc: &'a Map<String, Value>, key: &str, now_s: i64) -> Option<&'a Value> {
    if let Some(flat) = doc.get(key) {
        if let Some(rec) = doc
            .get("_settings_until")
            .and_then(Value::as_object)
            .and_then(|u| u.get(key))
            .and_then(Value::as_object)
        {
            let until = rec.get("until").and_then(Value::as_f64).unwrap_or(0.0);
            let same_val = rec.get("value") == Some(flat);
            if until > 0.0 && same_val && (now_s as f64) >= until {
                let prior_present = rec.get("prior_present").and_then(Value::as_bool) == Some(true);
                return if prior_present { rec.get("prior") } else { None };
            }
        }
        if !flat.is_null() {
            return Some(flat);
        }
    }
    let mut cur: Option<&Value> = None;
    for (idx, part) in key.split('.').enumerate() {
        cur = if idx == 0 {
            doc.get(part)
        } else {
            cur.and_then(Value::as_object).and_then(|m| m.get(part))
        };
    }
    cur.filter(|v| !v.is_null())
}

fn read_int_setting(
    doc: &Map<String, Value>,
    key: &str,
    default: i64,
    min: i64,
    max: i64,
    now_s: i64,
) -> Result<i64, String> {
    let Some(val) = effective_setting(doc, key, now_s) else {
        return Ok(default);
    };
    let n = val
        .as_i64()
        .ok_or_else(|| format!("{key} must be an integer in {min}..={max}"))?;
    if !(min..=max).contains(&n) {
        return Err(format!("{key}={n} outside {min}..={max}"));
    }
    Ok(n)
}

fn read_words_setting(doc: &Map<String, Value>, key: &str, now_s: i64) -> Vec<String> {
    read_words_setting_or_default(doc, key, Vec::new(), now_s)
}

fn read_words_setting_or_default(
    doc: &Map<String, Value>,
    key: &str,
    default: Vec<String>,
    now_s: i64,
) -> Vec<String> {
    match effective_setting(doc, key, now_s) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(s)) => s
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => default,
    }
}

fn shipped_fab_words(key: &str) -> Vec<String> {
    fleetd_store::settings::catalog::Catalog::shipped_fab()
        .default_of(key)
        .and_then(fleetd_store::settings::val::as_list)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| match v {
                    fleetd_store::settings::val::Value::Str(s) => {
                        let t = s.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn load_settings(
    fab_root: &Path,
    repo: &Path,
    queue_door_override: Option<&Path>,
    now_s: i64,
) -> Result<SettingsLoad, String> {
    let settings_path = fab_root.join("_global").join("settings.json");
    let doc: Map<String, Value> = match read_regular(&settings_path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("invalid settings {}: {e}", settings_path.display()))?
            .as_object()
            .cloned()
            .ok_or_else(|| format!("settings {} is not a JSON object", settings_path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(format!("cannot read settings {}: {e}", settings_path.display())),
    };

    if effective_setting(&doc, "land.door.engine_enabled", now_s).and_then(Value::as_bool) == Some(false) {
        return Ok(SettingsLoad::Disabled("land.door.engine_enabled is false".to_owned()));
    }

    let ready_max_age_s = read_int_setting(&doc, "land.ready_max_age_s", DEFAULT_READY_MAX_AGE_S, 0, 604_800, now_s)?;
    if ready_max_age_s == 0 {
        return Ok(SettingsLoad::Disabled("land.ready_max_age_s is 0".to_owned()));
    }

    let max_per_pass = read_int_setting(&doc, "land.autoland.max_per_pass", DEFAULT_MAX_PER_PASS as i64, 1, 20, now_s)? as usize;
    let every_s = read_int_setting(&doc, "land.autoland.every_s", DEFAULT_EVERY_S, 15, 3600, now_s)?;
    let git_timeout_s = read_int_setting(&doc, GIT_TIMEOUT_KEY, DEFAULT_GIT_TIMEOUT_S, 1, 600, now_s)? as u64;

    // Explicit empty `land.queue_door` always switches the queue door off, even when a caller supplies --queue-door.
    let door_setting = effective_setting(&doc, "land.queue_door", now_s).and_then(Value::as_str);
    if door_setting.is_some_and(|s| s.trim().is_empty()) {
        return Ok(SettingsLoad::Disabled("land.queue_door is explicitly empty".to_owned()));
    }

    let queue_door = if let Some(ov) = queue_door_override {
        if !fs::metadata(ov).is_ok_and(|m| m.is_file()) {
            return Err(format!("--queue-door {} is not a regular file", ov.display()));
        }
        ov.to_path_buf()
    } else {
        let rel_str = door_setting.unwrap_or(DEFAULT_QUEUE_DOOR);
        let rel = Path::new(rel_str);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return Err(format!("land.queue_door {rel_str:?} must be checkout-relative with no '..'"));
        }
        let path = repo.join(rel);
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            return Err(format!("land.queue_door {} is not a regular file", path.display()));
        }
        path
    };

    let held_refs = read_words_setting(&doc, "land.held_refs", now_s);
    let risky_paths = read_words_setting_or_default(&doc, RISKY_PATHS_KEY, shipped_fab_words(RISKY_PATHS_KEY), now_s);

    Ok(SettingsLoad::Enabled(AutolandSettings {
        ready_max_age_s,
        max_per_pass,
        every_s,
        queue_door,
        held_refs,
        risky_paths,
        git_timeout_s,
    }))
}

// ---------------------------------------------------------------------------
// Native meld agreement discovery (never quoted prose)
// ---------------------------------------------------------------------------

fn epoch_stamp(text: &str) -> Option<i64> {
    text.match_indices("[MELD").find_map(|(i, _)| {
        let mut j = i + 5;
        if text[j..].starts_with("-INVITE") {
            j += 7;
        }
        let rest = text[j..].strip_prefix(" e:")?;
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let n = rest[..digits].parse::<i64>().ok()?;
        rest[digits..].starts_with(']').then_some(n)
    })
}

fn seed_stamp(text: &str) -> Option<i64> {
    let t = text.trim_start();
    let rest = t.strip_prefix("[MELD e:")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let n = rest[..digits].parse::<i64>().ok()?;
    rest[digits..].starts_with("] PROBLEM: ").then_some(n)
}

fn floor_marker(text: &str) -> Option<&'static str> {
    let t = text.trim_end();
    ["YIELD", "HOLD", "DONE", "ABORT"]
        .into_iter()
        .find(|m| t.ends_with(&format!("[{m}]")))
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '-')
}

fn parse_seed_parties(seed: &str, fallback_from: &str) -> Vec<String> {
    let mut parties = Vec::new();
    let mut convener = None::<String>;
    for (i, _) in seed.match_indices("convener=") {
        let after = &seed[i + 9..];
        let end = after.chars().take_while(|&c| is_name_char(c)).map(char::len_utf8).sum::<usize>();
        if end == 0 {
            continue;
        }
        let name = &after[..end];
        if let Some(inv_rest) = after[end..].strip_prefix(" invited=") {
            convener = Some(name.to_owned());
            let inv_end = inv_rest
                .chars()
                .take_while(|&c| is_name_char(c) || c == ',')
                .map(char::len_utf8)
                .sum::<usize>();
            let tail = &inv_rest[inv_end..];
            if inv_end > 0 && (tail.starts_with(" |") || tail.starts_with(" cap=")) {
                parties.push(name.to_owned());
                for p in inv_rest[..inv_end].split(',').filter(|s| !s.is_empty()) {
                    parties.push(p.to_owned());
                }
                return parties;
            }
        }
    }
    if let Some(c) = convener {
        parties.push(c);
    } else if !fallback_from.is_empty() {
        parties.push(fallback_from.to_owned());
    }
    parties
}

/// Verify that the meld room's latest epoch lifecycle itself reached `state == "agreed"` on `record.tip`
/// with matching posted `[DONE]` countersigns, returning the latest matching `[DONE]` timestamp if any.
fn verify_room_agreed(
    store: &ChatStore,
    room: &str,
    record: &agreement::RoomRecord,
    tip: &str,
    now_s: i64,
) -> Result<Option<i64>, String> {
    let got = read_checked(store, room);
    if got.fault.is_some() || got.rows.is_empty() {
        return Err("room_unreadable".to_owned());
    }
    let mut latest_seed: Option<(i64, String, String)> = None;
    for row in &got.rows {
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if let Some(ep) = seed_stamp(text) {
            let from = row.get("from").and_then(Value::as_str).unwrap_or("").to_owned();
            if latest_seed.as_ref().is_none_or(|(cur, _, _)| ep >= *cur) {
                latest_seed = Some((ep, from, text.to_owned()));
            }
        }
    }
    let Some((epoch, convener, seed_text)) = latest_seed else {
        return Err("no_meld_seed".to_owned());
    };
    let parties = parse_seed_parties(&seed_text, &convener);
    let mut spoken = Vec::new();
    let mut latest_done_ts: Option<i64> = None;
    for row in &got.rows {
        // door.rs `parse`: a foreign row or a reaction says nothing, and a [DONE] counts only when the door sealed it
        // (meld_marker DONE); a plain post that quotes one is no close.
        if row.get("foreign").is_some_and(|f| !f.is_null())
            || row.get("react").is_some_and(|r| !(r.is_null() || r == &Value::Bool(false)))
        {
            continue;
        }
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if epoch_stamp(text) != Some(epoch) {
            continue;
        }
        let from = row.get("from").and_then(Value::as_str).unwrap_or("").to_owned();
        let at = meeting::row_time(row.get("ts").and_then(Value::as_str));
        let marker = floor_marker(text)
            .filter(|m| *m != "DONE" || row.get("meld_marker").and_then(Value::as_str) == Some("DONE"))
            .map(str::to_owned);
        if marker.as_deref() == Some("DONE")
            && record.seats.contains(&from)
            && meldblock::parse_outcome(text)
                .0
                .and_then(|b| b.get("tip").cloned())
                .as_deref()
                == Some(tip)
        {
            if let Some(t) = at {
                latest_done_ts = Some(latest_done_ts.map_or(t, |cur| cur.max(t)));
            }
        }
        spoken.push(Spoken {
            from,
            text: text.to_owned(),
            at,
            marker,
            ready: None,
        });
    }
    let fallback = if meeting::norms_search(&seed_text).is_some() {
        Norms::default()
    } else {
        Norms {
            style: Some("pair".to_owned()),
            stall_m: Some(30),
            abandon_h: Some(4),
            quote: Some(false),
            ..Norms::default()
        }
    };
    let norms = meeting::read_norms(&seed_text, &fallback);
    let life = meeting::lifecycle(&spoken, &parties, now_s, &norms, Some(record));
    if life.state != "agreed" {
        return Err(format!("lifecycle:{}:{}", life.state, life.why));
    }
    Ok(latest_done_ts)
}

fn discover_agreed_candidates(
    store: &ChatStore,
    state_root: &Path,
    ready_max_age_s: i64,
    now_s: i64,
) -> Discovery {
    let mut out = Discovery {
        aged: Vec::new(),
        fresh_count: 0,
        skipped: Vec::new(),
        errors: Vec::new(),
    };
    let blocks_dir = store.chat_dir.join(STATE_SUBDIR).join(MELD_BLOCK_FAMILY);
    let Ok(rd) = fs::read_dir(&blocks_dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();

    let mut by_tip: BTreeMap<String, AgreedCandidate> = BTreeMap::new();
    // A tip some room stands SPLIT or HOLD on (or holds a blocking hold over) is not landed off another room's AGREED.
    let mut dissent: BTreeMap<String, String> = BTreeMap::new();

    for path in paths {
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let mut rows: Vec<MeldBlockRow> = Vec::new();
        let mut bad_line = false;
        for line in bytes.split(|&b| b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)) {
            match serde_json::from_slice::<MeldBlockRow>(line) {
                Ok(r) => rows.push(r),
                Err(e) => {
                    out.errors.push(format!("{}: malformed meld block: {e}", path.display()));
                    bad_line = true;
                    break;
                }
            }
        }
        if bad_line || rows.is_empty() {
            continue;
        }
        let room = rows[0].room.clone();
        let project = rows[0].project.clone();
        if room.is_empty() || rows.iter().any(|r| r.room != room || r.project != project) {
            out.errors.push(format!("{}: inconsistent room/project metadata", path.display()));
            continue;
        }
        let ctx = TargetContext {
            domain_id: "local",
            project_id: project.as_deref(),
            repo_id: None,
        };
        // Judge the rows this file holds: the live files are named by the agreeing caller's project
        // (`<sha256(project\0room)[..16]>-<room>.jsonl`), which the rows themselves do not record, so a lookup by
        // room name alone (`room_record_with` with no project) reads an empty file name and hears no block.
        let record = match agreement::room_record_of_rows(store, state_root, &ctx, &room, &rows) {
            Ok(r) => r,
            Err(e) => {
                out.errors.push(format!("{room}: room_record_of_rows failed: {e}"));
                continue;
            }
        };
        if record.outcome != "AGREED" || !record.blocking_holds.is_empty() {
            if matches!(record.outcome.as_str(), "SPLIT" | "HOLD") || !record.blocking_holds.is_empty() {
                // The room's own tip under a hold, and every tip a seat's latest block names with an outcome other than
                // AGREED (a SPLIT verdict carries no tip of its own; its seats' blocks do).
                let mut latest: BTreeMap<&str, &MeldBlockRow> = BTreeMap::new();
                for r in &rows {
                    latest.insert(r.seat.as_str(), r);
                }
                let named = latest.values().filter(|r| r.block.outcome != "AGREED").map(|r| r.block.tip.as_str());
                for t in record.tip.as_deref().into_iter().chain(named).filter_map(|t| meldblock::code_tip(Some(t))) {
                    dissent.entry(t).or_insert_with(|| room.clone());
                }
            }
            let why = if record.blocking_holds.is_empty() { format!("outcome:{}", record.outcome) } else { "blocking_hold".to_owned() };
            out.skipped.push(json!({"room": room, "why": why}));
            continue;
        }
        let Some(tip) = meldblock::code_tip(record.tip.as_deref()) else {
            out.skipped.push(json!({"room": room, "why": "non_code_tip"}));
            continue;
        };
        let done_ts = match verify_room_agreed(store, &room, &record, &tip, now_s) {
            Ok(ts) => ts,
            Err(why) => {
                out.skipped.push(json!({"room": room, "tip": tip, "why": why}));
                continue;
            }
        };
        let block_ts = rows
            .iter()
            .filter(|r| {
                record.seats.contains(&r.seat)
                    && r.block.outcome == "AGREED"
                    && r.block.tip == tip
            })
            .filter_map(|r| UtcTimestamp::parse_iso_utc(&r.ts).map(|t| t.unix_parts().0))
            .max();
        let agreed_at = match (block_ts, done_ts) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => {
                out.skipped.push(json!({"room": room, "tip": tip, "why": "missing_timestamp"}));
                continue;
            }
        };
        let age_s = now_s - agreed_at;
        if age_s < ready_max_age_s {
            out.fresh_count += 1;
            out.skipped.push(json!({"room": room, "tip": tip, "why": "too_fresh", "age_s": age_s}));
            continue;
        }
        let cand = AgreedCandidate { room, tip: tip.clone(), agreed_at, age_s, seats: record.seats };
        by_tip
            .entry(tip)
            .and_modify(|cur| {
                if (cand.agreed_at, &cand.room) < (cur.agreed_at, &cur.room) {
                    *cur = cand.clone();
                }
            })
            .or_insert(cand);
    }

    let mut aged: Vec<AgreedCandidate> = Vec::new();
    for (tip, cand) in by_tip {
        if let Some(other) = dissent.get(&tip) {
            out.skipped.push(json!({"room": cand.room, "tip": tip, "why": format!("dissent_in_room:{other}")}));
            continue;
        }
        aged.push(cand);
    }
    aged.sort_by(|a, b| a.agreed_at.cmp(&b.agreed_at).then_with(|| a.tip.cmp(&b.tip)));
    out.aged = aged;
    out
}

// ---------------------------------------------------------------------------
// Queue state, git checks (never touching FETCH_HEAD), and ledger
// ---------------------------------------------------------------------------

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn open_ticket_tips(queue_dir: &Path) -> Result<BTreeSet<String>, String> {
    let mut tips = BTreeSet::new();
    let dir = queue_dir.join("tickets");
    let rd = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(tips),
        Err(e) => return Err(format!("read {}: {e}", dir.display())),
    };
    for ent in rd {
        let ent = ent.map_err(|e| format!("read dir entry in {}: {e}", dir.display()))?;
        let path = ent.path();
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| format!("ticket {} is not valid UTF-8", path.display()))?;
        for line in text.lines() {
            if let Some(sha) = line.strip_prefix("tip ").map(str::trim) {
                if is_sha40(sha) {
                    tips.insert(sha.to_owned());
                }
            }
        }
    }
    Ok(tips)
}

fn answered_tips(queue_dir: &Path) -> Result<BTreeSet<String>, String> {
    let mut tips = BTreeSet::new();
    let res_dir = queue_dir.join("results");
    match fs::read_dir(&res_dir) {
        Ok(rd) => {
            for ent in rd {
                let ent = ent.map_err(|e| format!("read dir entry in {}: {e}", res_dir.display()))?;
                let path = ent.path();
                let bytes = match read_regular(&path) {
                    Ok(b) => b,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("read {}: {e}", path.display())),
                };
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| format!("result {} is not valid UTF-8", path.display()))?;
                for line in text.lines() {
                    if let Some(rest) = line.strip_prefix("RESULT ") {
                        if let Some(sha) = rest.split_whitespace().nth(1) {
                            if is_sha40(sha) {
                                tips.insert(sha.to_owned());
                            }
                        }
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("read {}: {e}", res_dir.display())),
    }
    let runs_path = queue_dir.join("land_runs.jsonl");
    match read_regular(&runs_path) {
        Ok(bytes) => {
            for line in bytes.split(|&b| b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)) {
                if let Ok(val) = serde_json::from_slice::<Value>(line) {
                    if let Some(sha) = val.get("tip").and_then(Value::as_str).filter(|s| is_sha40(s)) {
                        tips.insert(sha.to_owned());
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("read {}: {e}", runs_path.display())),
    }
    Ok(tips)
}

fn read_ledger(queue_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = queue_dir.join(LEDGER_FILE);
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))
}

fn write_ledger(queue_dir: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    fs::create_dir_all(queue_dir).map_err(|e| format!("create {}: {e}", queue_dir.display()))?;
    let bytes = Value::Object(doc.clone()).to_string();
    replace_atomic(
        &queue_dir.join(LEDGER_FILE),
        bytes.as_bytes(),
        ReplaceOptions { mode: 0o600 },
    )
    .map_err(|e| format!("write {}: {e}", queue_dir.join(LEDGER_FILE).display()))
}

fn append_run_audit(queue_dir: &Path, row: &Value) -> Result<(), String> {
    fs::create_dir_all(queue_dir).map_err(|e| format!("create {}: {e}", queue_dir.display()))?;
    let path = queue_dir.join(RUNS_FILE);
    let mut f = open_no_follow(&path, OpenOptions::new().create(true).append(true), false)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    writeln!(f, "{row}").map_err(|e| format!("write {}: {e}", path.display()))
}

fn git_timeout() -> Duration {
    Duration::from_secs(GIT_TIMEOUT_S.load(Ordering::Relaxed))
}

fn git_cmd_raw(repo: &Path, args: &[&str], timeout: Duration) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo).args(args);
    let b = child::bounded(&mut cmd, None, timeout).map_err(|e| format!("git {args:?}: {e}"))?;
    if !b.finished() {
        return Err(format!("git {args:?} timed out after {}s", timeout.as_secs()));
    }
    Ok((b.code().unwrap_or(-1), b.out_text(), b.err_text()))
}

fn git_cmd_timeout(repo: &Path, args: &[&str], timeout: Duration) -> Result<(i32, String, String), String> {
    let (code, out, err) = git_cmd_raw(repo, args, timeout)?;
    Ok((code, out.trim().to_owned(), err.trim().to_owned()))
}

fn git_cmd(repo: &Path, args: &[&str]) -> Result<(i32, String, String), String> {
    git_cmd_timeout(repo, args, git_timeout())
}

fn git_cmd_network(repo: &Path, args: &[&str]) -> Result<(i32, String, String), String> {
    git_cmd_timeout(repo, args, git_timeout())
}

struct TempRefGuard {
    repo: PathBuf,
    refname: String,
}

impl Drop for TempRefGuard {
    fn drop(&mut self) {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.repo).args(["update-ref", "-d", &self.refname]);
        let _ = child::bounded(&mut cmd, None, Duration::from_secs(5));
    }
}

fn fetch_fresh_trunk(repo: &Path, remote: &str) -> Result<TempRefGuard, String> {
    let refname = format!("refs/land-train/autoland-main.{}", std::process::id());
    let refspec = format!("+refs/heads/main:{refname}");
    let (code, _, err) = git_cmd_network(repo, &["fetch", "-q", "--no-write-fetch-head", "--", remote, &refspec])?;
    if code != 0 {
        return Err(format!("cannot fetch main from {remote}: {err}"));
    }
    Ok(TempRefGuard {
        repo: repo.to_path_buf(),
        refname,
    })
}

fn remote_branch_heads(repo: &Path, remote: &str) -> Result<BTreeMap<String, String>, String> {
    let (code, out, err) = git_cmd_network(repo, &["ls-remote", "--heads", "--", remote])?;
    if code != 0 {
        return Err(format!("cannot list branches on {remote}: {err}"));
    }
    let mut map = BTreeMap::new();
    for line in out.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(refname)) = (parts.next(), parts.next()) else { continue };
        if !is_sha40(sha) || refname == "refs/heads/main" || refname.starts_with("refs/heads/land-queue/") {
            continue;
        }
        map.entry(sha.to_owned()).or_insert_with(|| refname.to_owned());
    }
    Ok(map)
}

/// Whether some open ticket's tip already carries `tip` (its author queued a child of it, a merge of main say).
fn carried_by(repo: &Path, tip: &str, tickets: &BTreeSet<String>) -> bool {
    let others: Vec<&String> = tickets.iter().filter(|t| t.as_str() != tip).collect();
    if others.is_empty() {
        return false;
    }
    let mut input = format!("{tip}\n");
    for t in others {
        input.push('^');
        input.push_str(t);
        input.push('\n');
    }
    let mut cmd = Command::new("git");
    cmd.current_dir(repo).args(["rev-list", "-n1", "--ignore-missing", "--stdin"]);
    child::bounded(&mut cmd, Some(input.as_bytes()), git_timeout())
        .is_ok_and(|b| b.ok() && b.out.iter().all(u8::is_ascii_whitespace))
}

fn ensure_commit_present(repo: &Path, remote: &str, tip: &str, heads: &BTreeMap<String, String>) -> Result<bool, String> {
    if matches!(git_cmd(repo, &["cat-file", "-t", tip]), Ok((0, ref t, _)) if t == "commit") {
        return Ok(true);
    }
    let Some(refname) = heads.get(tip) else {
        return Ok(false);
    };
    git_cmd_network(repo, &["fetch", "-q", "--no-write-fetch-head", "--", remote, refname])?;
    Ok(matches!(git_cmd(repo, &["cat-file", "-t", tip]), Ok((0, ref t, _)) if t == "commit"))
}

fn normalize_rel_path(raw: &str) -> &str {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix("./").or_else(|| s.strip_prefix('/')) {
        s = rest;
    }
    s
}

/// Matches `land.read.risky_paths` rules (shipped_fab.json): a word ending in `/` is a directory prefix;
/// any other word names one file or a directory of that name.
fn path_matches_risky(path: &str, patterns: &[String]) -> bool {
    let p = normalize_rel_path(path);
    if p.is_empty() {
        return false;
    }
    for raw in patterns {
        let w = normalize_rel_path(raw);
        if w.is_empty() {
            continue;
        }
        if w.ends_with('/') {
            if p.starts_with(w) {
                return true;
            }
        } else if p == w || (p.len() > w.len() && p.starts_with(w) && p.as_bytes()[w.len()] == b'/') {
            return true;
        }
    }
    false
}

fn touched_paths(repo: &Path, trunk_ref: &str, tip: &str) -> Result<Vec<String>, String> {
    let range = format!("{trunk_ref}...{tip}");
    let (code, out, err) = git_cmd_raw(
        repo,
        // --no-renames: a rename names both its old and its new path, so moving a risky file out of its risky
        // path is still a touch of that path.
        &["diff", "--no-renames", "--name-only", "-z", &range, "--"],
        git_timeout(),
    )?;
    if code != 0 {
        return Err(format!("git diff --name-only {range}: {}", err.trim()));
    }
    Ok(out.split('\0').filter(|s| !s.is_empty()).map(str::to_owned).collect())
}

fn seat_family_word(
    state_root: &Path,
    global: &Path,
    seat: &str,
    words: &BTreeMap<String, String>,
) -> Option<String> {
    let map = match fleetd_seats::record::record_read(state_root, seat) {
        Ok(Some(map)) => map,
        // An unreadable record is UNKNOWN, never absent (record_read's contract): no older copy stands in for it.
        Err(_) => return None,
        Ok(None) if global != state_root => fleetd_seats::record::record_read(global, seat).ok().flatten()?,
        Ok(None) => return None,
    };
    fleetd_seats::record::family_word(&fleetd_seats::record::NameFacts::of_map(&map), words).ok()
}

/// Distinct known model families represented among `seats`. Unknown or unregistered seats are omitted
/// so callers fail closed whenever fewer than 2 distinct known families agreed.
fn agreeing_known_families(
    state_root: &Path,
    global: &Path,
    seats: &[String],
    words: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut families = BTreeSet::new();
    for seat in seats {
        if let Some(fam) = seat_family_word(state_root, global, seat, words) {
            families.insert(fam);
        }
    }
    families
}

fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> bool {
    matches!(git_cmd(repo, &["merge-base", "--is-ancestor", ancestor, descendant]), Ok((0, _, _)))
}

/// The commit each `land.held_refs` name stands on. A name no ref carries is no hold; a git call that fails or times
/// out is an error for the whole pass, never a dropped hold.
fn resolve_held_commits(repo: &Path, remote: &str, held_refs: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for raw in held_refs {
        for spec in [format!("refs/remotes/{remote}/{raw}^{{commit}}"), format!("{raw}^{{commit}}")] {
            let (code, sha, err) =
                git_cmd(repo, &["rev-parse", "-q", "--verify", &spec]).map_err(|e| format!("held ref {raw}: {e}"))?;
            match code {
                0 if is_sha40(&sha) => {
                    out.push((raw.clone(), sha));
                    break;
                }
                // Only a quiet negative lookup permits trying the next spelling.
                1 if sha.is_empty() && err.is_empty() => continue,
                _ => return Err(format!("held ref {raw}: git rev-parse returned no usable commit (exit {code})")),
            }
        }
    }
    Ok(out)
}

fn matches_held_ref(repo: &Path, tip: &str, trunk_ref: &str, held: &[(String, String)]) -> Option<String> {
    for (name, held_sha) in held {
        match git_cmd(repo, &["merge-base", tip, held_sha]) {
            Ok((0, mb, _)) if is_sha40(&mb) => {
                if !is_ancestor(repo, &mb, trunk_ref) {
                    return Some(name.clone());
                }
            }
            Ok((1, mb, err)) if mb.is_empty() && err.is_empty() => {} // No common ancestor.
            // A timeout, fatal exit, or malformed response cannot clear a hold.
            _ => return Some(format!("{name}:unreadable")),
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Agreed but in no ticket: what the resident's agreed-owed leg asks about (fleetd-tasks resident/agreedowed.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct AgreeRecord {
    first_at: i64,
    last: (i64, u64),
}

/// The agreements said so far, kept between looks so each look reads only what the rooms gained since the last one.
/// The pass above lands on a meld record alone; this only asks a seat, so it also hears an agreement said in a plain
/// room ("AGREED on SHA", "READ-OK SHA"), which is how most of them are given, as well as withdrawals/HOLD/SPLIT.
#[derive(Default)]
pub struct SaidAgreed {
    /// Each file read: its inode and the offset the next look starts from.
    files: BTreeMap<PathBuf, (u64, u64)>,
    /// Monotonic read counter so same-second events in one file keep their file order.
    seq: u64,
    /// (tip or its prefix, the seat that agreed) -> first agreement timestamp and latest agreement order.
    said: BTreeMap<(String, String), AgreeRecord>,
    /// (tip or its prefix, the seat that withdrew, held, or split) -> last_withdrawn_order.
    withdrawn: BTreeMap<(String, String), (i64, u64)>,
}

/// The agreements the resident look holds, for the heap census: the look's closure alone owns them.
static SAID: Mutex<Option<Weak<Mutex<SaidAgreed>>>> = Mutex::new(None);

pub(crate) fn publish_said(said: &Arc<Mutex<SaidAgreed>>) {
    *SAID.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::downgrade(said));
}

/// One heap census row of [`SaidAgreed`]: (owner, source field, bound, its entries and bytes).
type SaidField = (&'static str, &'static str, &'static str, fn(&SaidAgreed) -> (usize, u64));

pub(crate) fn register_said(census: &crate::heap::HeapCensus) {
    use fleetd_infra::heap::{bytes_of, Reading};
    const WINDOW: &str = "one per tip and seat heard within land.agreed_owed.window_d";
    let fields: [SaidField; 3] = [
        ("land.agreed_owed.files", "land_autoland.rs:SaidAgreed::files", "one per room or meld record file in the chat folder", |s| {
            (s.files.len(), bytes_of(&s.files))
        }),
        ("land.agreed_owed.said", "land_autoland.rs:SaidAgreed::said", WINDOW, |s| (s.said.len(), bytes_of(&s.said))),
        ("land.agreed_owed.withdrawn", "land_autoland.rs:SaidAgreed::withdrawn", WINDOW, |s| (s.withdrawn.len(), bytes_of(&s.withdrawn))),
    ];
    for (owner, field, kind, pick) in fields {
        census.register(move || {
            let row = Reading::new(owner, field, kind);
            let held = SAID.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(Weak::upgrade);
            let Some(said) = held else { return row };
            row.read(&said, |row, s| {
                let (entries, bytes) = pick(s);
                row.entries(entries).bytes(bytes)
            })
        });
    }
}

fleetd_infra::heap_opaque!(AgreeRecord);

impl SaidAgreed {
    fn read(&mut self, chat_dir: &Path, since: i64) -> Result<(), String> {
        let mut here = BTreeSet::new();
        self.said.retain(|_, rec| rec.last.0 >= since);
        self.withdrawn.retain(|_, (at, _)| *at >= since);
        for (dir, records) in [(chat_dir.to_path_buf(), false), (chat_dir.join(STATE_SUBDIR).join(MELD_BLOCK_FAMILY), true)] {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("read {}: {e}", dir.display())),
            };
            for path in rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jsonl")) {
                self.read_file(&path, records, since).map_err(|e| format!("read {}: {e}", path.display()))?;
                here.insert(path);
            }
        }
        // A room that is gone takes its offset with it.
        self.files.retain(|path, _| here.contains(path));
        Ok(())
    }

    fn read_file(&mut self, path: &Path, records: bool, since: i64) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        let mut fh = match open_no_follow(path, OpenOptions::new().read(true), false) {
            Ok(fh) => fh,
            // A room retired between the listing and the open.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let meta = fh.metadata()?;
        let from = match self.files.get(path) {
            Some((ino, at)) if *ino == meta.ino() && *at <= meta.len() => *at,
            _ if meta.mtime() < since => return Ok(()),
            _ => 0,
        };
        let mut bytes = Vec::new();
        if from < meta.len() {
            fh.seek(SeekFrom::Start(from))?;
            fh.read_to_end(&mut bytes)?;
        }
        // A row still being written is read whole by the next look.
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for line in bytes[..whole].split(|b| *b == b'\n') {
            let Ok(text) = std::str::from_utf8(line) else { continue };
            if records || may_carry_verdict(text) {
                self.hear(text, records, since);
            }
        }
        self.files.insert(path.to_path_buf(), (meta.ino(), from + whole as u64));
        Ok(())
    }

    fn record_agree(&mut self, tip: String, seat: &str, at: i64) {
        self.seq += 1;
        let ord = (at, self.seq);
        self.said
            .entry((tip, seat.to_owned()))
            .and_modify(|rec| {
                rec.first_at = rec.first_at.min(at);
                if ord > rec.last {
                    rec.last = ord;
                }
            })
            .or_insert(AgreeRecord { first_at: at, last: ord });
    }

    fn record_withdraw(&mut self, tip: String, seat: &str, at: i64) {
        self.seq += 1;
        let ord = (at, self.seq);
        self.withdrawn
            .entry((tip, seat.to_owned()))
            .and_modify(|last_ord| {
                if ord > *last_ord {
                    *last_ord = ord;
                }
            })
            .or_insert(ord);
    }

    fn hear(&mut self, line: &str, records: bool, since: i64) {
        let stamp = |ts: &str| UtcTimestamp::parse_iso_utc(ts).map(|t| t.unix_parts().0).filter(|at| *at >= since);
        if records {
            let Ok(row) = serde_json::from_str::<MeldBlockRow>(line) else { return };
            let (Some(at), Some(tip)) = (stamp(&row.ts), meldblock::code_tip(Some(row.block.tip.as_str()))) else { return };
            if row.block.outcome == "AGREED" {
                if !row.author {
                    self.record_agree(tip, &row.seat, at);
                }
            } else {
                self.record_withdraw(tip, &row.seat, at);
            }
            return;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else { return };
        let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        let foreign = row.get("foreign").is_some_and(|f| !f.is_null());
        let react = row.get("react").is_some_and(|r| !(r.is_null() || r == &Value::Bool(false)));
        let Some(at) = stamp(word("ts")) else { return };
        if foreign || react || word("from").is_empty() {
            return;
        }
        let body = word("text");
        for tip in agreed_shas(body) {
            self.record_agree(tip, word("from"), at);
        }
        for tip in withdrawn_shas(body) {
            self.record_withdraw(tip, word("from"), at);
        }
    }
}

fn may_carry_verdict(raw_json_line: &str) -> bool {
    ["AGREED", "READ-OK", "HOLD", "SPLIT", "MELD OUTCOME", "withdraw", "WITHDRAW", "retract", "RETRACT", "revoke", "REVOKE"]
        .iter()
        .any(|needle| raw_json_line.contains(needle))
}

fn is_sha_word(w: &str) -> bool {
    (10..=40).contains(&w.len())
        && w.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && w.bytes().any(|b| b.is_ascii_digit())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Strip markdown fenced code blocks and `>` quoted lines so quoted or pasted examples never count as live verdicts.
fn unquoted_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.starts_with('>') {
            continue;
        }
        out.push(line);
    }
    out
}

/// Whether `byte_pos` sits inside an inline `"..."`, `'...'`, or `` `...` `` span on `line`.
fn inside_inline_quote(line: &str, byte_pos: usize) -> bool {
    let (mut in_backtick, mut in_double, mut in_single, mut prev) = (false, false, false, None::<char>);
    for (idx, ch) in line.char_indices() {
        if idx >= byte_pos {
            break;
        }
        match ch {
            '`' => in_backtick = !in_backtick,
            '"' if !in_backtick => in_double = !in_double,
            '\'' if !in_backtick && !in_double && (in_single || prev.is_none_or(|p| !p.is_alphanumeric())) => {
                in_single = !in_single;
            }
            _ => {}
        }
        prev = Some(ch);
    }
    in_backtick || in_double || in_single
}

fn clause_before(before: &str) -> &str {
    let cut = [". ", "; ", "! ", "? ", "|", "(", "["]
        .iter()
        .filter_map(|s| before.rfind(s).map(|i| i + s.len()))
        .max()
        .unwrap_or(0);
    &before[cut..]
}

fn nearby_sha<'a>(before: &'a str, after: &'a str, strip_heads: &[&str]) -> (Option<&'a str>, &'a str) {
    let end = [". ", "; ", ") ", "|"].iter().filter_map(|s| after.find(s)).min().unwrap_or(after.len());
    let near_end = after[..end]
        .char_indices()
        .nth(90)
        .map_or(end, |(i, _)| i);
    let near = &after[..near_end];
    let head = strip_heads.iter().fold(before.trim_end(), |b, s| b.strip_suffix(s).unwrap_or(b));
    let ahead = head.trim_end_matches([' ', ':', '*', '`', '-', ',']).rsplit(|c| !is_word_char(c)).next().unwrap_or("");
    let tip = near.split(|c| !is_word_char(c)).find(|w| is_sha_word(w)).or(Some(ahead).filter(|w| is_sha_word(w)));
    (tip, near)
}

/// The commits `text` says it agrees to: an unquoted meld outcome block's tip, or the sha beside AGREED or READ-OK in
/// one unquoted, non-question, non-negated sentence. Quoted lines, fenced code blocks, inline quotes, `MELD SUBMIT:`
/// author submissions, questions, and retracted/requested/negated agreements name none.
fn agreed_shas(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let lines: Vec<&str> = unquoted_lines(text).into_iter().filter(|l| !l.contains("MELD SUBMIT:")).collect();
    let unquoted = lines.join("\n");
    if let Some(block) = meldblock::parse_outcome(&unquoted).0.filter(|b| b.get("outcome").is_some_and(|o| o == "AGREED")) {
        out.extend(meldblock::code_tip(block.get("tip").map(String::as_str)));
    }
    const STOP_NEAR: &[&str] = &[
        "not", "no", "never", "without", "until", "unless", "needs", "need", "awaiting", "await", "waiting",
        "requesting", "request", "asking", "ask", "if", "once", "when", "whether",
        "withdraw", "withdrawing", "withdrawn", "retract", "retracting", "retracted",
        "revoke", "revoking", "revoked", "supersede", "superseding", "superseded",
        "cancel", "canceling", "cancelled", "was", "were",
    ];
    for line in lines {
        for word in ["AGREED", "READ-OK"] {
            for (at, _) in line.match_indices(word) {
                let (before, after) = (&line[..at], &line[at + word.len()..]);
                if before.ends_with(is_word_char) || after.starts_with(is_word_char) || inside_inline_quote(line, at) {
                    continue;
                }
                let prev_words: Vec<String> = clause_before(before)
                    .split_whitespace()
                    .rev()
                    .take(3)
                    .map(|w| w.trim_matches(|c| !is_word_char(c)).to_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect();
                if prev_words.first().is_some_and(|w| w == "for")
                    || prev_words.iter().any(|w| STOP_NEAR.contains(&w.as_str()))
                {
                    continue;
                }
                let (tip, near) = nearby_sha(before, after, &["MELD OUTCOME", "READ FIRST"]);
                if near.contains('?') {
                    continue;
                }
                if let Some(tip) = tip {
                    out.push(tip.to_owned());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The commits `text` withdraws, holds, or splits on: a non-AGREED unquoted meld outcome block, or an unquoted
/// `HOLD` (never the `[HOLD]` floor marker), `SPLIT`, or explicit `withdraw`/`retract`/`revoke` beside a sha.
fn withdrawn_shas(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let lines: Vec<&str> = unquoted_lines(text).into_iter().filter(|l| !l.contains("MELD SUBMIT:")).collect();
    let unquoted = lines.join("\n");
    if let Some(block) = meldblock::parse_outcome(&unquoted).0.filter(|b| b.get("outcome").is_some_and(|o| o != "AGREED")) {
        out.extend(meldblock::code_tip(block.get("tip").map(String::as_str)));
    }
    const CLEAR_HOLD: &[&str] = &["no", "not", "lift", "lifted", "lifting", "clear", "cleared", "clearing", "drop", "dropped", "remove", "removed"];
    for line in lines {
        for word in ["HOLD", "SPLIT"] {
            for (at, _) in line.match_indices(word) {
                let (before, after) = (&line[..at], &line[at + word.len()..]);
                if before.ends_with(is_word_char) || after.starts_with(is_word_char) || inside_inline_quote(line, at) {
                    continue;
                }
                if word == "HOLD" && before.ends_with('[') && after.starts_with(']') {
                    continue;
                }
                let prev_words: Vec<String> = clause_before(before)
                    .split_whitespace()
                    .rev()
                    .take(2)
                    .map(|w| w.trim_matches(|c| !is_word_char(c)).to_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect();
                if prev_words.iter().any(|w| CLEAR_HOLD.contains(&w.as_str())) {
                    continue;
                }
                let (tip, near) = nearby_sha(before, after, &["MELD OUTCOME"]);
                if !near.contains('?') {
                    if let Some(tip) = tip {
                        out.push(tip.to_owned());
                    }
                }
            }
        }
        let lower = line.to_ascii_lowercase();
        for verb in ["withdrawing", "withdrawn", "withdraw", "retracting", "retracted", "retract", "revoking", "revoked", "revoke"] {
            for (at, _) in lower.match_indices(verb) {
                let (before, after) = (&line[..at], &line[at + verb.len()..]);
                if before.ends_with(is_word_char) || after.starts_with(is_word_char) || inside_inline_quote(line, at) {
                    continue;
                }
                let (tip, near) = nearby_sha(before, after, &[]);
                if !near.contains('?') {
                    if let Some(tip) = tip {
                        out.push(tip.to_owned());
                    }
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The last answer each tip got from the queue: when, and its outcome word (`land_runs.jsonl`).
fn last_answers(queue_dir: &Path) -> Result<BTreeMap<String, (i64, String)>, String> {
    let path = queue_dir.join("land_runs.jsonl");
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let mut out: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for row in bytes.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok()) {
        let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        let tip = word("tip");
        if !is_sha40(tip) {
            continue;
        }
        let Some(at) = UtcTimestamp::parse_iso_utc(word("ts")).map(|t| t.unix_parts().0) else { continue };
        if out.get(tip).is_none_or(|(was, _)| at >= *was) {
            out.insert(tip.to_owned(), (at, word("outcome").to_owned()));
        }
    }
    Ok(out)
}

/// What the agreed-owed question reads.
pub struct OwedInputs<'a> {
    pub repo: &'a Path,
    pub chat_dir: &'a Path,
    pub queue_dir: &'a Path,
    pub held_refs: &'a [String],
    /// Agreements older than this are not asked about.
    pub since: i64,
    /// A tip with at least this percent of its changed lines on main counts as landed in another form.
    pub landed_pct: f64,
    /// A seat's name today: the seat that wrote a tip and the one that agreed are compared by it.
    pub name_now: &'a dyn Fn(&str) -> String,
}

/// Whether `tip`'s own work is on `trunk` though the commit is not: every own patch is there (`git cherry`), or at
/// least `pct` percent of its changed lines (both added and removed) are already reflected on `trunk`. Never suppresses
/// solely on equal commit subjects or empty `+` lines (pure deletions).
fn landed_in_another_form(git: &dyn Fn(&[&str]) -> Result<String, String>, trunk: &str, tip: &str, pct: f64) -> Result<bool, String> {
    if git(&["cherry", trunk, tip])?.lines().all(|l| l.starts_with('-')) {
        return Ok(true);
    }
    let mine_raw = git(&["-c", "core.quotePath=false", "diff", "-U0", "--no-renames", "--no-ext-diff", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", &format!("{trunk}...{tip}"), "--"])?;
    if mine_raw.trim().is_empty() {
        return Ok(true);
    }
    let (mine_all, paths) = changed_lines(&mine_raw);
    let substantive = mine_all.keys().any(|(_, _, t)| t.chars().any(char::is_alphanumeric));
    let mine: BTreeMap<(&str, char, &str), usize> = if substantive {
        mine_all.into_iter().filter(|((_, _, t), _)| t.chars().any(char::is_alphanumeric)).collect()
    } else {
        mine_all
    };
    let all: usize = mine.values().sum();
    if all == 0 {
        if paths.is_empty() {
            return Ok(false);
        }
        let mut args = vec!["-c", "core.quotePath=false", "--literal-pathspecs", "diff", "--no-renames", "--no-ext-diff", "--no-color", trunk, tip, "--"];
        args.extend(paths);
        return Ok(git(&args)?.trim().is_empty());
    }
    let mut args = vec!["-c", "core.quotePath=false", "--literal-pathspecs", "diff", "-U0", "--no-renames", "--no-ext-diff", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", trunk, tip, "--"];
    args.extend(paths);
    let left_raw = git(&args)?;
    let (left_all, _) = changed_lines(&left_raw);
    let left: BTreeMap<(&str, char, &str), usize> = if substantive {
        left_all.into_iter().filter(|((_, _, t), _)| t.chars().any(char::is_alphanumeric)).collect()
    } else {
        left_all
    };
    let missing: usize = mine.iter().map(|(line, n)| left.get(line).map_or(0, |m| *m.min(n))).sum();
    Ok((all - missing) as f64 * 100.0 >= pct * all as f64)
}

type DiffCounts<'a> = BTreeMap<(&'a str, char, &'a str), usize>;

/// Each non-blank line a `-U0` diff adds or removes, keyed by `(path, '+'|'-', trimmed_text)`, plus all touched paths.
fn changed_lines(diff: &str) -> (DiffCounts<'_>, BTreeSet<&str>) {
    let (mut out, mut paths, mut old_path, mut new_path, mut in_head) = (BTreeMap::new(), BTreeSet::new(), "", "", false);
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_head = true;
            old_path = "";
            new_path = "";
        } else if line.starts_with("@@ ") {
            in_head = false;
        } else if in_head {
            if let Some(p) = line.strip_prefix("--- a/") {
                old_path = p.trim_end_matches('\t');
                if !old_path.is_empty() {
                    paths.insert(old_path);
                }
            } else if let Some(p) = line.strip_prefix("+++ b/") {
                new_path = p.trim_end_matches('\t');
                if !new_path.is_empty() {
                    paths.insert(new_path);
                }
            }
        } else if let Some(text) = line.strip_prefix('+').map(str::trim).filter(|t| !t.is_empty() && !new_path.is_empty()) {
            *out.entry((new_path, '+', text)).or_default() += 1;
        } else if let Some(text) = line.strip_prefix('-').map(str::trim).filter(|t| !t.is_empty() && !old_path.is_empty()) {
            *out.entry((old_path, '-', text)).or_default() += 1;
        }
    }
    (out, paths)
}

/// Every tip a seat other than its author agreed to that a branch still stands on, whose own commits are not on main, and
/// that no open ticket carries. Reads the checkout's remote-tracking refs as they stand (no fetch), writes nothing. A tip
/// that is on main in another form counts as landed ([`landed_in_another_form`]). Any reading
/// that fails is an error for the whole look, so nothing is owed on a guess.
pub fn agreed_without_ticket(said: &mut SaidAgreed, i: &OwedInputs<'_>) -> Result<Vec<fleetd_tasks::resident::agreedowed::AgreedTip>, String> {
    const TRUNK: &str = "refs/remotes/origin/main";
    let git = |args: &[&str]| -> Result<String, String> {
        match git_cmd_raw(i.repo, args, git_timeout())? {
            (0, out, _) => Ok(out),
            (_, _, err) => Err(format!("git {}: {}", args.join(" "), err.trim())),
        }
    };
    said.read(i.chat_dir, i.since)?;
    let mut heads: BTreeMap<String, String> = BTreeMap::new();
    for line in git(&["for-each-ref", "--format=%(objectname) %(refname)", "refs/remotes/origin/"])?.lines() {
        let Some((sha, name)) = line.split_once(' ') else { continue };
        let name = name.strip_prefix("refs/remotes/origin/").unwrap_or(name);
        if name != "main" && name != "HEAD" && !name.starts_with("land-queue/") {
            heads.entry(sha.to_owned()).or_insert_with(|| name.to_owned());
        }
    }
    let resolve_tip = |prefix: &str| -> Option<&str> {
        let mut at_tip = heads.range(prefix.to_owned()..).take_while(|(sha, _)| sha.starts_with(prefix));
        match (at_tip.next(), at_tip.next()) {
            (Some((sha, _)), None) => Some(sha.as_str()),
            _ => None,
        }
    };
    let mut agreed: BTreeMap<&str, BTreeMap<String, AgreeRecord>> = BTreeMap::new();
    for ((prefix, seat), &rec) in &said.said {
        if let Some(sha) = resolve_tip(prefix) {
            let cur_seat = (i.name_now)(seat);
            agreed
                .entry(sha)
                .or_default()
                .entry(cur_seat)
                .and_modify(|cur| {
                    cur.first_at = cur.first_at.min(rec.first_at);
                    if rec.last > cur.last {
                        cur.last = rec.last;
                    }
                })
                .or_insert(rec);
        }
    }
    if agreed.is_empty() {
        return Ok(Vec::new());
    }
    let mut withdrawn: BTreeMap<&str, BTreeMap<String, (i64, u64)>> = BTreeMap::new();
    for ((prefix, seat), &w_ord) in &said.withdrawn {
        if let Some(sha) = resolve_tip(prefix) {
            let cur_seat = (i.name_now)(seat);
            withdrawn
                .entry(sha)
                .or_default()
                .entry(cur_seat)
                .and_modify(|ord| {
                    if w_ord > *ord {
                        *ord = w_ord;
                    }
                })
                .or_insert(w_ord);
        }
    }
    let open = open_ticket_tips(i.queue_dir)?;
    let answers = last_answers(i.queue_dir)?;
    let held = resolve_held_commits(i.repo, "origin", i.held_refs)?;
    let mut out = Vec::new();
    for (tip, by_map) in agreed {
        if open.contains(tip)
            || carried_by(i.repo, tip, &open)
            || matches_held_ref(i.repo, tip, TRUNK, &held).is_some()
            || answers.get(tip).is_some_and(|(_, w)| matches!(w.as_str(), "pushed" | "already"))
        {
            continue;
        }
        if withdrawn.get(tip).is_some_and(|w_map| {
            w_map.iter().any(|(w_seat, w_ord)| by_map.get(w_seat).is_none_or(|rec| rec.last <= *w_ord))
        }) {
            continue;
        }
        let own = git(&["log", "--no-merges", "--format=%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)%x1f%s", &format!("{TRUNK}..{tip}")])?;
        let own: Vec<(&str, &str)> = own.lines().filter_map(|l| l.split_once('\u{1f}')).collect();
        let author = own.iter().find_map(|(seat, _)| seat.split(',').map(str::trim).find(|s| !s.is_empty())).map(|s| (i.name_now)(s));
        let by: Vec<(String, i64)> = by_map
            .into_iter()
            .filter(|(seat, _)| author.as_ref() != Some(seat))
            .map(|(seat, rec)| (seat, rec.first_at))
            .collect();
        let Some(first) = by.iter().map(|(_, at)| *at).min().filter(|_| !own.is_empty()) else { continue };
        if landed_in_another_form(&git, TRUNK, tip, i.landed_pct)? {
            continue;
        }
        let answer = answers.get(tip).filter(|(at, _)| *at > first);
        out.push(fleetd_tasks::resident::agreedowed::AgreedTip {
            tip: tip.to_owned(),
            lane: heads.get(tip).cloned().unwrap_or_default(),
            author,
            lead: None,
            by: by.into_iter().map(|(seat, _)| seat).collect(),
            since: answer.map_or(first, |(at, _)| *at) as f64,
            answered: answer.map(|(_, word)| word.clone()),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Queue door invocation
// ---------------------------------------------------------------------------

enum DoorOutcome {
    Queued(String),
    AlreadyLanded,
    Refused(String),
    Transient(String),
    Error(String),
}

fn invoke_queue_door(args: &CliArgs, fab_root: &Path, door: &Path, cand: &AgreedCandidate) -> DoorOutcome {
    let short: String = cand.tip.chars().take(12).collect();
    let msg = format!("autoland: aged agreed meld {} ({short})", cand.room);
    let mut cmd = Command::new("bash");
    cmd.arg(door)
        .arg("--queue")
        .arg(&cand.tip)
        .arg("-m")
        .arg(&msg)
        .current_dir(&args.repo)
        // Strip resident/driver control variables so a queue door invoked from inside `scripts/land --resident`
        // launches a real waiter instead of inheriting `LAND_DRIVER=1` (which skips queueing and deadlocks on lock fd 9).
        .env_remove("LAND_DRIVER")
        .env_remove("LAND_DRIVER_LOG")
        .env_remove("LAND_DRIVER_PASS")
        .env_remove("LAND_RESIDENT_BOOTED")
        .env_remove("LAND_RESIDENT_UNIT")
        .env_remove("LAND_HANDOVER_FROM")
        .env_remove("LAND_QUEUE_LOG")
        .env("LAND_QUEUE_DIR", &args.queue_dir)
        .env("FAB_HOME", fab_root)
        .env("LAND_REMOTE", &args.remote)
        // One seat per tip: scripts/land's queue_stack merges a seat's second --queue onto its waiting ticket and moves
        // that ticket's lane, so a shared "auto-land" seat would merge two authors' agreed tips and push onto one's lane.
        .env("FLEET_CHAT_NAME", format!("{AUTOLAND_SEAT}.{short}"))
        .env_remove("FLEET_SEAT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return DoorOutcome::Error(format!("spawn queue door failed: {e}")),
    };

    let timeout_s = std::env::var("LAND_AUTOLAND_QUEUE_TIMEOUT_S")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_QUEUE_TIMEOUT_S);
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return DoorOutcome::Transient(format!("queue door timed out after {timeout_s}s"));
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => return DoorOutcome::Error(format!("wait queue door failed: {e}")),
        }
    }

    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return DoorOutcome::Error(format!("read queue door output failed: {e}")),
    };
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    classify_door_output(code, &stdout, &stderr)
}

fn classify_door_output(code: i32, stdout: &str, stderr: &str) -> DoorOutcome {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("QUEUED ") {
            let mut parts = rest.split_whitespace();
            let _sha = parts.next();
            let ticket = parts.next().unwrap_or("").to_owned();
            if !ticket.is_empty() {
                return DoorOutcome::Queued(ticket);
            }
        }
        if trimmed.starts_with("RESULT already ") || trimmed.starts_with("RESULT pushed ") {
            return DoorOutcome::AlreadyLanded;
        }
        if trimmed.starts_with("RESULT red ")
            || trimmed.starts_with("RESULT conflict ")
            || trimmed.starts_with("RESULT refused ")
            || trimmed.starts_with("RESULT withdrawn ")
        {
            return DoorOutcome::Refused(trimmed.to_owned());
        }
    }
    let combined = format!("{stdout}\n{stderr}");
    let lower = combined.to_ascii_lowercase();
    if code == 5 || lower.contains("queue full") || lower.contains("p0-only") || lower.contains("admit") {
        let summary = combined
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("admission backpressure")
            .trim()
            .to_owned();
        return DoorOutcome::Transient(summary);
    }
    let summary = combined
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output")
        .trim()
        .to_owned();
    DoorOutcome::Error(format!("exit {code}: {summary}"))
}

// ---------------------------------------------------------------------------
// Pass orchestration
// ---------------------------------------------------------------------------

fn gauge_json(items: &[&AgreedCandidate]) -> Value {
    json!({
        "count": items.len(),
        "oldest_age_s": items.first().map(|c| c.age_s),
    })
}

fn run_pass(
    args: &CliArgs,
    fab_root: &Path,
    state_root: &Path,
    global: &Path,
    store: &ChatStore,
    settings: &AutolandSettings,
    now_s: i64,
) -> Value {
    let mut disc = discover_agreed_candidates(store, state_root, settings.ready_max_age_s, now_s);
    if disc.aged.is_empty() {
        return json!({
            "status": "ok",
            "ready_max_age_s": settings.ready_max_age_s,
            "every_s": settings.every_s,
            "fresh_agreed": disc.fresh_count,
            "gauge_before": {"count": 0, "oldest_age_s": null},
            "gauge_after": {"count": 0, "oldest_age_s": null},
            "queued": [],
            "skipped": disc.skipped,
            "errors": disc.errors,
        });
    }

    // The cheap filters first, from files alone: a pass whose aged tips are all queued, answered or already settled by an
    // earlier pass starts no git at all (protection 1).
    let open_tickets = match open_ticket_tips(&args.queue_dir) {
        Ok(t) => t,
        Err(why) => {
            disc.errors.push(why);
            return json!({"status": "error", "queued": [], "skipped": disc.skipped, "errors": disc.errors});
        }
    };
    let answered = match answered_tips(&args.queue_dir) {
        Ok(t) => t,
        Err(why) => {
            disc.errors.push(why);
            return json!({"status": "error", "queued": [], "skipped": disc.skipped, "errors": disc.errors});
        }
    };
    let mut ledger = match read_ledger(&args.queue_dir) {
        Ok(l) => l,
        Err(why) => {
            disc.errors.push(why);
            return json!({"status": "error", "queued": [], "skipped": disc.skipped, "errors": disc.errors});
        }
    };
    let mut pending: Vec<AgreedCandidate> = Vec::new();
    for cand in std::mem::take(&mut disc.aged) {
        let why = if open_tickets.contains(&cand.tip) {
            "already_queued"
        } else if answered.contains(&cand.tip) {
            "already_answered"
        } else if ledger.contains_key(&cand.tip) {
            "already_attempted"
        } else {
            pending.push(cand);
            continue;
        };
        disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": why}));
    }
    if pending.is_empty() {
        return json!({
            "status": "ok",
            "ready_max_age_s": settings.ready_max_age_s,
            "every_s": settings.every_s,
            "fresh_agreed": disc.fresh_count,
            "gauge_before": {"count": 0, "oldest_age_s": null},
            "gauge_after": {"count": 0, "oldest_age_s": null},
            "queued": [],
            "skipped": disc.skipped,
            "errors": disc.errors,
        });
    }

    let mut ledger_dirty = false;
    let settle = |ledger: &mut Map<String, Value>, cand: &AgreedCandidate, why: &str| {
        ledger.insert(cand.tip.clone(), json!({"outcome": "skipped", "why": why, "room": cand.room, "at": now_s}));
    };
    let heads = match remote_branch_heads(&args.repo, &args.remote) {
        Ok(h) => h,
        Err(why) => {
            disc.errors.push(why);
            return json!({"status": "error", "queued": [], "skipped": disc.skipped, "errors": disc.errors});
        }
    };
    let mut on_heads: Vec<AgreedCandidate> = Vec::new();
    for cand in pending {
        if heads.contains_key(&cand.tip) {
            on_heads.push(cand);
        } else {
            // Settled for good: no branch stands on it now, and a lane that moved on does not come back to an old sha.
            settle(&mut ledger, &cand, "not_a_branch_head");
            ledger_dirty = true;
            disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "not_a_branch_head"}));
        }
    }
    let flush = |ledger: &Map<String, Value>, dirty: bool, errors: &mut Vec<String>| {
        if dirty {
            if let Err(why) = write_ledger(&args.queue_dir, ledger) {
                errors.push(why);
            }
        }
    };
    if on_heads.is_empty() {
        flush(&ledger, ledger_dirty, &mut disc.errors);
        return json!({
            "status": "ok",
            "ready_max_age_s": settings.ready_max_age_s,
            "every_s": settings.every_s,
            "fresh_agreed": disc.fresh_count,
            "gauge_before": {"count": 0, "oldest_age_s": null},
            "gauge_after": {"count": 0, "oldest_age_s": null},
            "queued": [],
            "skipped": disc.skipped,
            "errors": disc.errors,
        });
    }

    let trunk_guard = match fetch_fresh_trunk(&args.repo, &args.remote) {
        Ok(g) => g,
        Err(why) => {
            disc.errors.push(why);
            flush(&ledger, ledger_dirty, &mut disc.errors);
            return json!({
                "status": "error",
                "ready_max_age_s": settings.ready_max_age_s,
                "queued": [],
                "skipped": disc.skipped,
                "errors": disc.errors,
            });
        }
    };
    let held_commits = match resolve_held_commits(&args.repo, &args.remote, &settings.held_refs) {
        Ok(held) => held,
        Err(why) => {
            disc.errors.push(why);
            flush(&ledger, ledger_dirty, &mut disc.errors);
            return json!({
                "status": "error",
                "ready_max_age_s": settings.ready_max_age_s,
                "queued": [],
                "skipped": disc.skipped,
                "errors": disc.errors,
            });
        }
    };
    let mut name_families: Option<BTreeMap<String, String>> = None;

    let mut actionable: Vec<AgreedCandidate> = Vec::new();
    for cand in on_heads {
        match ensure_commit_present(&args.repo, &args.remote, &cand.tip, &heads) {
            Ok(true) => {}
            Ok(false) => {
                disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "commit_not_found"}));
                continue;
            }
            Err(why) => {
                disc.errors.push(format!("{}: {why}", cand.tip));
                disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "fetch_failed"}));
                continue;
            }
        }
        if is_ancestor(&args.repo, &cand.tip, &trunk_guard.refname) {
            settle(&mut ledger, &cand, "already_on_main");
            ledger_dirty = true;
            disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "already_on_main"}));
            continue;
        }
        if carried_by(&args.repo, &cand.tip, &open_tickets) {
            disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "carried_by_open_ticket"}));
            continue;
        }
        if let Some(held_name) = matches_held_ref(&args.repo, &cand.tip, &trunk_guard.refname, &held_commits) {
            disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": format!("held_ref:{held_name}")}));
            continue;
        }
        // D-a: tips touching any `land.read.risky_paths` path require >= 2 distinct known model families;
        // fail closed on same-family, unknown-family, or unreadable diffs.
        if !settings.risky_paths.is_empty() {
            match touched_paths(&args.repo, &trunk_guard.refname, &cand.tip) {
                Ok(paths) => {
                    if paths.iter().any(|p| path_matches_risky(p, &settings.risky_paths)) {
                        let words = name_families.get_or_insert_with(|| fleetd_seats::record::name_families_table(global));
                        let families = agreeing_known_families(state_root, global, &cand.seats, words);
                        if families.len() < 2 {
                            disc.skipped.push(json!({
                                "room": cand.room,
                                "tip": cand.tip,
                                "why": "same_family_risky",
                                "families": families.into_iter().collect::<Vec<_>>(),
                            }));
                            continue;
                        }
                    }
                }
                Err(why) => {
                    disc.errors.push(format!("{}: {why}", cand.tip));
                    disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "risky_paths_unreadable"}));
                    continue;
                }
            }
        }
        actionable.push(cand);
    }

    let before_refs: Vec<&AgreedCandidate> = actionable.iter().collect();
    let gauge_before = gauge_json(&before_refs);

    let mut queued = Vec::new();
    let mut resolved_tips: BTreeSet<String> = BTreeSet::new();

    for cand in actionable.iter().take(settings.max_per_pass) {
        if args.dry_run {
            queued.push(json!({"room": cand.room, "tip": cand.tip, "age_s": cand.age_s, "dry_run": true}));
            resolved_tips.insert(cand.tip.clone());
            continue;
        }
        match invoke_queue_door(args, fab_root, &settings.queue_door, cand) {
            DoorOutcome::Queued(ticket) => {
                ledger.insert(
                    cand.tip.clone(),
                    json!({"outcome": "queued", "ticket": ticket, "room": cand.room, "at": now_s}),
                );
                ledger_dirty = true;
                resolved_tips.insert(cand.tip.clone());
                queued.push(json!({
                    "room": cand.room,
                    "tip": cand.tip,
                    "ticket": ticket,
                    "age_s": cand.age_s,
                }));
            }
            DoorOutcome::AlreadyLanded => {
                ledger.insert(
                    cand.tip.clone(),
                    json!({"outcome": "already_landed", "room": cand.room, "at": now_s}),
                );
                ledger_dirty = true;
                resolved_tips.insert(cand.tip.clone());
                disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "already_landed"}));
            }
            DoorOutcome::Refused(detail) => {
                ledger.insert(
                    cand.tip.clone(),
                    json!({"outcome": "refused", "detail": detail, "room": cand.room, "at": now_s}),
                );
                ledger_dirty = true;
                resolved_tips.insert(cand.tip.clone());
                disc.skipped.push(json!({"room": cand.room, "tip": cand.tip, "why": "door_refused", "detail": detail}));
            }
            DoorOutcome::Transient(why) => {
                disc.errors.push(format!("{}: {why}", cand.tip));
                break;
            }
            DoorOutcome::Error(why) => {
                disc.errors.push(format!("{}: {why}", cand.tip));
            }
        }
    }

    if ledger_dirty {
        if let Err(why) = write_ledger(&args.queue_dir, &ledger) {
            disc.errors.push(why);
        }
    }

    let remaining: Vec<&AgreedCandidate> = actionable
        .iter()
        .filter(|c| !resolved_tips.contains(&c.tip))
        .collect();
    let gauge_after = gauge_json(&remaining);

    if !args.dry_run && (!actionable.is_empty() || !disc.errors.is_empty()) {
        let audit = json!({
            "ts": epoch_ts(now_s),
            "threshold_s": settings.ready_max_age_s,
            "max_per_pass": settings.max_per_pass,
            "gauge_before": gauge_before,
            "gauge_after": gauge_after,
            "queued": queued,
            "errors": disc.errors,
        });
        if let Err(why) = append_run_audit(&args.queue_dir, &audit) {
            disc.errors.push(why);
        }
    }

    drop(trunk_guard);

    json!({
        "status": "ok",
        "ready_max_age_s": settings.ready_max_age_s,
        "every_s": settings.every_s,
        "fresh_agreed": disc.fresh_count,
        "gauge_before": gauge_before,
        "gauge_after": gauge_after,
        "queued": queued,
        "skipped": disc.skipped,
        "errors": disc.errors,
    })
}
